//! The agent as a Reticulum destination: the control uplink.
//!
//! The mirror of `crates/platform-index/src/node.rs`, on the other end of the
//! wire. An index that wants to deploy on this node opens a Link to this
//! destination and issues authenticated create/stop/remove/list requests, so the
//! agent needs **no inbound port and no public IP** — the same property the
//! platform sells to its users (`DESIGN.md` §2.3, `PLAN.md` §8 phase 4). The
//! loopback HTTP API (`api.rs`) stays for local use; this is for remote use.
//!
//! # Authentication is challenge/response; authorization is the allowlist
//!
//! The agent is the verifier; the index is the client. `platform_auth` does the
//! cryptography verbatim: the agent holds an `Authenticator` keyed to **its own**
//! identity hash, the index calls `answer_challenge` with that hash as audience,
//! and a signature bound to one agent is worthless at another (already pinned in
//! `platform_auth::tests::a_signature_for_one_index_is_worthless_at_another`).
//!
//! Authorization is separate and lives here: the operator's `trusted_indexes`
//! list. `Authenticator::verify` derives the caller's identity from the signing
//! key — never from a client-supplied hash — and the agent admits the session
//! only if that identity is in the list. **The check is repeated on every op,
//! not just at verify:** a session token alone is never enough, so an index
//! removed from the allowlist is refused on its next request, not its next
//! login. Empty `trusted_indexes` refuses every caller — hosting off, the same
//! shape as `HostingConfig.games` empty meaning hosting off.
//!
//! # Why not reject at the link
//!
//! `LinkRequestPolicy` is `AcceptAll`/`AcceptNone` only; `RequestEndpointPolicy`
//! has an `AllowList` variant but it wants a `&'static [IdentityHash]` we do not
//! have at compile time, and `cx.requester` is `Option` — only `Some` if the
//! peer *volunteered* its identity, which a stranger will not. So the link is
//! accepted and every mutating request is rejected without a valid session
//! token, the same pattern `DetailsEndpoint` uses (`game-bridge/src/relay.rs`).
//!
//! # Trust direction, stated plainly
//!
//! From the user's side, agents are untrusted — user-contributed nodes
//! (`DESIGN.md` §5). From the agent's side, the index it talks to is trusted:
//! the operator put it in `trusted_indexes`. The index authenticates to the
//! agent with its own key, and it passes the end-user's identity hash as
//! `spec.owner`, which the agent stamps onto the container as `OWNER_LABEL`
//! unchanged (`agent.rs`). Quota enforcement stays the index's job.

use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{anyhow, Result};
use personal_rns::prelude::*;
use personal_rns::load_or_create_identity_secret;
use prns_core::identity::{IdentityHash, PrivateIdentityMaterial};
use tokio::sync::{oneshot, Mutex};
use tokio::task::LocalSet;
use tracing::{debug, info, warn};

use platform_auth::{Authenticator, ChallengeResponse, Session};

use crate::agent::Agent;
use crate::config::{AgentConfig, UplinkConfig};
use crate::uplink_wire::*;

/// How often the agent re-announces its control destination.
const ANNOUNCE_INTERVAL_SECS: u64 = 30;

/// Reticulum app name + aspect the agent announces under. An index discovers
/// agents the same way it discovers game servers — by hearing the announce —
/// though this increment wires nodes statically (`PLAN.md` §8 phase 4).
pub const AGENT_APP_NAME: &str = "platform-agent";
pub const AGENT_ASPECT: &str = "control";

/// What the control destination announces. **Never empty and never printable:**
/// a launcher cannot tell an announce's aspect, and an empty or text payload
/// decodes as a legacy server, so this node's control address showed up in
/// every browser as an unnamed "older server". `0xFE` is neither the server
/// record's version nor valid UTF-8, so every build's `announce::decode`
/// refuses it and no browser lists it (the same rule as a repository seed's
/// announce, `game_bridge::repo_mesh`). The announce is not part of the
/// destination hash, so the address does not change.
pub const AGENT_ANNOUNCE: [u8; 4] = [0xFE, b'L', b'A', b'C'];

/// The single request endpoint every op rides on. One endpoint, op byte inside.
pub const CONTROL_ENDPOINT_ID: &str = "/platform-agent/control/1";

/// The largest request this destination reads: one `OP_BACKUP_WRITE` piece
/// and room for its header and the envelope.
const MAX_REQUEST_BYTES: u64 = (TRANSFER_CHUNK + 4 * 1024) as u64;

/// State the request endpoint handler sees.
struct UplinkState {
    agent: Arc<Agent>,
    auth: Mutex<Authenticator>,
    trusted: Vec<IdentityHash>,
}

/// A running agent uplink node. Dropping the handle stops it.
pub struct AgentUplinkNode {
    destination: DestinationHash,
    handle: PrnsNodeHandle,
    stop_tx: Option<oneshot::Sender<()>>,
    done: Option<oneshot::Receiver<()>>,
}

impl AgentUplinkNode {
    /// The destination an index links to. Also what the node announces.
    pub fn destination(&self) -> DestinationHash {
        self.destination
    }

    /// The node's command handle (`Send + Sync + Clone`, see `relay.rs`), so the
    /// local API can add, remove, rename and list mesh interfaces on the live
    /// node after it started (`interfaces.rs`, `PLAN.md` §13.5). The uplink was
    /// the only place a node was created and its interfaces were fixed at start;
    /// handing the handle out is what lets the web UI configure them live.
    pub fn handle(&self) -> PrnsNodeHandle {
        self.handle.clone()
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.done.take() {
            let _ = rx.await;
        }
    }
}

// ---- Authorization, factored so it tests without a Docker daemon ----------

/// Resolve a session token to a trusted identity, or refuse.
///
/// The trusted check runs on **every** op, not only at verify, so an index
/// removed from the allowlist is refused on its next request — the load-bearing
/// invariant `an_untrusted_index_cannot_create_an_instance_even_with_a_valid_signature`
/// and `a_trusted_index_removed_from_the_allowlist_is_killed_mid_session`.
async fn authorize(
    auth: &Mutex<Authenticator>,
    trusted: &[IdentityHash],
    token: &str,
    now: SystemTime,
) -> Result<IdentityHash, String> {
    let identity = auth.lock().await.authenticate(token, now).map_err(|e| e.to_string())?;
    if !trusted.iter().any(|h| h == &identity) {
        return Err("untrusted identity".to_string());
    }
    Ok(identity)
}

/// Verify a challenge response, then authorize the resulting session.
///
/// The single choke point: a valid signature from an identity the operator did
/// not list is refused and the session is burned, so it cannot be replayed. The
/// auth binding (audience, domain separation, one-shot nonce) is `platform_auth`'s
/// job; this is only the allowlist gate on top of it.
async fn verify_and_authorize(
    auth: &Mutex<Authenticator>,
    trusted: &[IdentityHash],
    response: ChallengeResponse,
    now: SystemTime,
) -> Result<Session, String> {
    let session = auth.lock().await.verify(&response, now).map_err(|e| e.to_string())?;
    // The signature verified. Re-authenticate to get the typed identity back,
    // then check the allowlist. An untrusted identity gets its just-minted
    // session revoked, not merely declined.
    let identity = auth.lock().await.authenticate(&session.token, now).map_err(|e| e.to_string())?;
    if !trusted.iter().any(|h| h == &identity) {
        auth.lock().await.revoke(&session.token);
        return Err("untrusted identity".to_string());
    }
    Ok(session)
}

// ---- The request endpoint ---------------------------------------------------

struct ControlEndpoint;

impl RequestEndpoint<Arc<UplinkState>> for ControlEndpoint {
    const ENDPOINT_ID: &'static str = CONTROL_ENDPOINT_ID;
    // Gating is in the handler: `POLICY` is a const and cannot see the runtime
    // allowlist, and `AllowList` wants a `&'static [IdentityHash]` we do not
    // have. Same constraint and same resolution as `DetailsEndpoint`.
    const POLICY: RequestEndpointPolicy = RequestEndpointPolicy::AllowAll;

    async fn handle(
        mut cx: RequestContext<'_, Arc<UplinkState>>,
        _node: &impl personal_rns::PrnsNodeApi,
    ) -> Result<(), Decline> {
        let now = SystemTime::now();
        let (op, body) = match decode_request(cx.data) {
            Ok(v) => v,
            Err(e) => {
                // We do not know the op, so the client sees an unknown op back
                // rather than a mis-paired response. Malformed input never
                // panics.
                let _ = cx.respond(encode_err(0, &e.to_string()));
                return Ok(());
            }
        };

        let resp = dispatch(cx.state, op, body, now).await;
        // Only a file piece or a spec outgrows a packet; every other reply is
        // capped to one by its encoder, and goes exactly as it always did.
        if resp.len() > MAX_BODY_LEN + 3 {
            let _ = cx.respond_resource(resp);
        } else {
            let _ = cx.respond(resp);
        }
        Ok(())
    }
}

/// One op. Returns the full response envelope so the handler can hand it to
/// `cx.respond` unchanged. Every path answers — a decline would leave the client
/// waiting on a timeout, and the client can render an error as easily as a result.
async fn dispatch(state: &Arc<UplinkState>, op: u8, body: &[u8], now: SystemTime) -> Vec<u8> {
    match op {
        OP_CHALLENGE => match state.auth.lock().await.issue_challenge(now) {
            Ok(challenge) => match payload_bytes(&challenge) {
                Ok(bytes) => encode_ok(OP_CHALLENGE, &bytes),
                Err(e) => encode_err(OP_CHALLENGE, &e.to_string()),
            },
            Err(e) => encode_err(OP_CHALLENGE, &e.to_string()),
        },

        OP_VERIFY => {
            let response: ChallengeResponse = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_VERIFY, &e.to_string()),
            };
            match verify_and_authorize(&state.auth, &state.trusted, response, now).await {
                Ok(session) => match payload_bytes(&session) {
                    Ok(bytes) => encode_ok(OP_VERIFY, &bytes),
                    Err(e) => encode_err(OP_VERIFY, &e.to_string()),
                },
                Err(msg) => encode_err(OP_VERIFY, &msg),
            }
        }

        OP_CREATE => {
            let req: CreateReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_CREATE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_CREATE, &msg);
            }
            // `spec.owner` already carries the end-user's identity hash; the
            // agent stamps `OWNER_LABEL` from it (`agent.rs`). The authenticated
            // index asserted it, and the operator trusted that index.
            match state.agent.create(req.spec).await {
                Ok(status) => match payload_bytes(&status) {
                    Ok(bytes) if fits(bytes.len()).is_ok() => encode_ok(OP_CREATE, &bytes),
                    Ok(bytes) => encode_err(OP_CREATE, &WireError::TooLarge(bytes.len()).to_string()),
                    Err(e) => encode_err(OP_CREATE, &e.to_string()),
                },
                Err(e) => encode_err(OP_CREATE, &format!("{e:#}")),
            }
        }

        OP_STOP => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_STOP, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_STOP, &msg);
            }
            match state.agent.stop(&req.instance_id).await {
                Ok(()) => encode_ok(OP_STOP, &[]),
                Err(e) => encode_err(OP_STOP, &format!("{e:#}")),
            }
        }

        OP_START => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_START, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_START, &msg);
            }
            match state.agent.start(&req.instance_id).await {
                Ok(()) => encode_ok(OP_START, &[]),
                Err(e) => encode_err(OP_START, &format!("{e:#}")),
            }
        }

        OP_LOGS => {
            let req: LogsReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_LOGS, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_LOGS, &msg);
            }
            match state.agent.logs(&req.instance_id, req.lines as usize).await {
                Ok(text) => encode_logs_resp(&text),
                Err(e) => encode_err(OP_LOGS, &format!("{e:#}")),
            }
        }

        OP_MAPS => {
            let req: MapsReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_MAPS, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_MAPS, &msg);
            }
            match state.agent.available_maps(&req.game_id).await {
                Ok(maps) => encode_maps_resp(&maps, req.offset),
                Err(e) => encode_err(OP_MAPS, &format!("{e:#}")),
            }
        }

        OP_MAP => {
            let req: MapReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_MAP, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_MAP, &msg);
            }
            // `change_map` validates the name and picks the words; nothing
            // from the request becomes a console line unchecked.
            match state.agent.change_map(&req.instance_id, &req.map).await {
                Ok(_) => encode_ok(OP_MAP, &[]),
                Err(e) => encode_err(OP_MAP, &format!("{e:#}")),
            }
        }

        OP_OWNER => {
            let req: OwnerReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_OWNER, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_OWNER, &msg);
            }
            match owner_call(&state.agent, &req).await {
                Ok(resp) => match payload_bytes(&resp) {
                    Ok(body) => encode_ok(OP_OWNER, &body),
                    Err(e) => encode_err(OP_OWNER, &e.to_string()),
                },
                Err(e) => encode_err(OP_OWNER, &format!("{e:#}")),
            }
        }

        OP_NODE => {
            let req: NodeReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_NODE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_NODE, &msg);
            }
            match node_call(&state.agent, &req).await {
                Ok(resp) => match payload_bytes(&resp) {
                    Ok(body) => encode_ok(OP_NODE, &body),
                    Err(e) => encode_err(OP_NODE, &e.to_string()),
                },
                Err(e) => encode_err(OP_NODE, &format!("{e:#}")),
            }
        }

        OP_BACKUPS => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_BACKUPS, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUPS, &msg);
            }
            match state.agent.backups(&req.instance_id).await {
                Ok(list) => encode_backups_resp(&list),
                Err(e) => encode_err(OP_BACKUPS, &format!("{e:#}")),
            }
        }

        OP_BACKUP_CREATE => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_BACKUP_CREATE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUP_CREATE, &msg);
            }
            match state.agent.create_backup(&req.instance_id).await {
                Ok(made) => match payload_bytes(&made) {
                    Ok(bytes) if fits(bytes.len()).is_ok() => encode_ok(OP_BACKUP_CREATE, &bytes),
                    Ok(bytes) => encode_err(OP_BACKUP_CREATE, &WireError::TooLarge(bytes.len()).to_string()),
                    Err(e) => encode_err(OP_BACKUP_CREATE, &e.to_string()),
                },
                Err(e) => encode_err(OP_BACKUP_CREATE, &format!("{e:#}")),
            }
        }

        OP_BACKUP_RESTORE => {
            let req: BackupReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_BACKUP_RESTORE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUP_RESTORE, &msg);
            }
            match state.agent.restore_backup(&req.instance_id, &req.name).await {
                Ok(()) => encode_ok(OP_BACKUP_RESTORE, &[]),
                Err(e) => encode_err(OP_BACKUP_RESTORE, &format!("{e:#}")),
            }
        }

        OP_BACKUP_DELETE => {
            let req: BackupReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_BACKUP_DELETE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUP_DELETE, &msg);
            }
            match state.agent.delete_backup(&req.instance_id, &req.name).await {
                Ok(()) => encode_ok(OP_BACKUP_DELETE, &[]),
                Err(e) => encode_err(OP_BACKUP_DELETE, &format!("{e:#}")),
            }
        }

        OP_REMOVE => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_REMOVE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_REMOVE, &msg);
            }
            match state.agent.remove(&req.instance_id).await {
                Ok(()) => encode_ok(OP_REMOVE, &[]),
                Err(e) => encode_err(OP_REMOVE, &format!("{e:#}")),
            }
        }

        OP_LIST => {
            let req: TokenReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_LIST, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_LIST, &msg);
            }
            // `list_detailed`, so an index deciding what to reap sees real
            // player counts rather than a field it would have to guess at.
            match state.agent.list_detailed().await {
                Ok(instances) => encode_list_resp(&instances, instances.len()),
                Err(e) => encode_err(OP_LIST, &format!("{e:#}")),
            }
        }

        OP_CAPACITY => {
            let req: TokenReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_CAPACITY, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_CAPACITY, &msg);
            }
            // Capacity is pulled, not pushed: the same authenticated link, no
            // index-side ingress endpoint. `Agent::capacity` is shared with the
            // loopback API so the two surfaces cannot answer differently.
            let resp = state.agent.capacity().await;
            match payload_bytes(&resp) {
                Ok(bytes) => encode_ok(OP_CAPACITY, &bytes),
                Err(e) => encode_err(OP_CAPACITY, &e.to_string()),
            }
        }

        OP_SPEC => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_SPEC, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_SPEC, &msg);
            }
            match state.agent.spec(&req.instance_id).await {
                Ok(spec) => match payload_bytes(&spec) {
                    Ok(bytes) => encode_ok(OP_SPEC, &bytes),
                    Err(e) => encode_err(OP_SPEC, &e.to_string()),
                },
                Err(e) => encode_err(OP_SPEC, &format!("{e:#}")),
            }
        }

        OP_DELTA_CREATE => {
            let req: DeltaReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_DELTA_CREATE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_DELTA_CREATE, &msg);
            }
            match state.agent.create_delta(&req.instance_id, req.since).await {
                Ok(made) => match payload_bytes(&made) {
                    Ok(bytes) if fits(bytes.len()).is_ok() => encode_ok(OP_DELTA_CREATE, &bytes),
                    Ok(bytes) => encode_err(OP_DELTA_CREATE, &WireError::TooLarge(bytes.len()).to_string()),
                    Err(e) => encode_err(OP_DELTA_CREATE, &e.to_string()),
                },
                Err(e) => encode_err(OP_DELTA_CREATE, &format!("{e:#}")),
            }
        }

        OP_DELTA_MERGE => {
            let req: BackupReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_DELTA_MERGE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_DELTA_MERGE, &msg);
            }
            match state.agent.merge_backup(&req.instance_id, &req.name).await {
                Ok(()) => encode_ok(OP_DELTA_MERGE, &[]),
                Err(e) => encode_err(OP_DELTA_MERGE, &format!("{e:#}")),
            }
        }

        OP_IDENTITY_READ => {
            let req: InstanceReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_IDENTITY_READ, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_IDENTITY_READ, &msg);
            }
            match state.agent.identity(&req.instance_id).await {
                Ok(found) => match payload_bytes(&IdentityResp { identity: found.map(hex::encode) }) {
                    Ok(bytes) => encode_ok(OP_IDENTITY_READ, &bytes),
                    Err(e) => encode_err(OP_IDENTITY_READ, &e.to_string()),
                },
                Err(e) => encode_err(OP_IDENTITY_READ, &format!("{e:#}")),
            }
        }

        OP_IDENTITY_SET => {
            let req: IdentitySetReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_IDENTITY_SET, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_IDENTITY_SET, &msg);
            }
            let Ok(bytes) = hex::decode(&req.identity) else {
                return encode_err(OP_IDENTITY_SET, "that is not a mesh identity");
            };
            match state.agent.set_identity(&req.instance_id, &bytes).await {
                Ok(()) => encode_ok(OP_IDENTITY_SET, &[]),
                Err(e) => encode_err(OP_IDENTITY_SET, &format!("{e:#}")),
            }
        }

        OP_BACKUP_READ => {
            let req: BackupReadReq = match parse_payload(body) {
                Ok(r) => r,
                Err(e) => return encode_err(OP_BACKUP_READ, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUP_READ, &msg);
            }
            match state.agent.backup_chunk(&req.instance_id, &req.name, req.offset, TRANSFER_CHUNK).await {
                Ok((total, data)) => encode_ok(OP_BACKUP_READ, &encode_chunk(total, &data)),
                Err(e) => encode_err(OP_BACKUP_READ, &format!("{e:#}")),
            }
        }

        OP_BACKUP_WRITE => {
            let (req, data) = match decode_write_body(body) {
                Ok(v) => v,
                Err(e) => return encode_err(OP_BACKUP_WRITE, &e.to_string()),
            };
            if let Err(msg) = authorize(&state.auth, &state.trusted, &req.token, now).await {
                return encode_err(OP_BACKUP_WRITE, &msg);
            }
            match state
                .agent
                .backup_upload_chunk(&req.instance_id, req.upload.as_deref(), req.offset, req.total, data)
                .await
            {
                Ok(progress) => match payload_bytes(&progress) {
                    Ok(bytes) => encode_ok(OP_BACKUP_WRITE, &bytes),
                    Err(e) => encode_err(OP_BACKUP_WRITE, &e.to_string()),
                },
                Err(e) => encode_err(OP_BACKUP_WRITE, &format!("{e:#}")),
            }
        }

        other => encode_err(other, "unknown op"),
    }
}

// ---- Starting the node ------------------------------------------------------

/// Parse a 32-char hex identity hash (validated by `config`) into the typed form.
fn parse_identity_hash(hex_str: &str) -> Result<IdentityHash> {
    let bytes = hex::decode(hex_str).map_err(|e| anyhow!("bad identity hash: {e}"))?;
    let arr: [u8; 16] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("identity hash is not 16 bytes"))?;
    Ok(IdentityHash::new(arr))
}

/// Start the Reticulum side of the agent.
///
/// `identity_secret_path` is loaded (or created on first run, like the bridge)
/// from `UplinkConfig`. The same key is the announce identity, the auth
/// audience, and the transport identity — one key, consistent.
/// The addresses an agent with this identity secret is reached at: its
/// identity hash, and the control destination an index names in its hosting
/// file. Derived from the secret alone, so `platform-agent --control-address`
/// prints exactly what `start` will serve, without starting anything.
pub fn addresses_of(secret: &[u8; 64]) -> Result<(IdentityHash, DestinationHash)> {
    let identity = PrivateIdentityMaterial::from_slice(&secret[..])
        .map_err(|e| anyhow!("agent identity key: {e:?}"))?;
    let destination = PreConfiguredDestination::Single {
        app_name: AGENT_APP_NAME,
        aspects: &[AGENT_ASPECT],
        identity: Zeroizing::new(*secret),
        announce_app_data: &AGENT_ANNOUNCE,
        proof: ProofStrategy::ProveAll,
        link_requests: LinkRequestPolicy::AcceptAll,
        ratchet: RatchetPolicy::NoRatchets,
        resource_strategy: ResourceStrategy::AcceptNone,
        maximum_request_bytes: Default::default(),
        request_endpoints: ServeMyRequestEndpoints::Yes,
    }
    .destination_hash()
    .map_err(|e| anyhow!("invalid agent destination: {e:?}"))?;
    Ok((identity.identity_hash(), destination))
}

/// The addresses of the agent whose identity lives at `config`'s path, creating
/// the identity on first use exactly as `start` does. Reads nothing else, so it
/// needs no Docker and no network.
pub fn control_address_of(config: &UplinkConfig) -> Result<(IdentityHash, DestinationHash)> {
    let secret = load_or_create_identity_secret(&config.identity_secret_path)
        .map_err(|e| anyhow!("loading agent identity: {e}"))?;
    addresses_of(&secret)
}

/// An uplink that trusts no index refuses every caller. On a node an index
/// should drive that is a mistake worth a warning. A node with a
/// `[controller]` needs an `[uplink]` for its identity alone (it signs in to
/// the controller with it, `config.rs`), and nothing drives it over the
/// uplink, so an empty list there is the setup, not a fault.
pub fn untrusting_uplink_is_expected(config: &AgentConfig) -> bool {
    config.controller.is_some()
}

pub async fn start(agent: Arc<Agent>, config: UplinkConfig) -> Result<AgentUplinkNode> {
    let secret = load_or_create_identity_secret(&config.identity_secret_path)
        .map_err(|e| anyhow!("loading agent identity: {e}"))?;
    let (identity_hash, destination_hash) = addresses_of(&secret)?;

    let trusted: Vec<IdentityHash> = config
        .trusted_indexes
        .iter()
        .map(|h| parse_identity_hash(h))
        .collect::<Result<_>>()?;
    let untrusting_is_expected = untrusting_uplink_is_expected(agent.config());

    let state = Arc::new(UplinkState {
        agent,
        auth: Mutex::new(Authenticator::new(identity_hash)),
        trusted,
    });

    // The init handshake carries the node handle out of the dedicated uplink
    // thread as well as the stop channel, so the local API can drive interfaces
    // on the live node (`interfaces.rs`). The handle is `Send + Sync`
    // (`relay.rs`), so moving it across the thread boundary is sound.
    let (init_tx, init_rx) =
        oneshot::channel::<Result<(oneshot::Sender<()>, PrnsNodeHandle)>>();
    let (done_tx, done_rx) = oneshot::channel::<()>();

    let tcp = config.tcp;
    let auto = config.auto;

    std::thread::Builder::new()
        .name("platform-agent-uplink".into())
        .stack_size(game_bridge::NODE_THREAD_STACK)
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(r) => r,
                Err(e) => {
                    let _ = init_tx.send(Err(anyhow!("build runtime: {e}")));
                    return;
                }
            };
            let local = LocalSet::new();
            rt.block_on(local.run_until(async move {
                let destination = PreConfiguredDestination::Single {
                    app_name: AGENT_APP_NAME,
                    aspects: &[AGENT_ASPECT],
                    identity: secret.clone(),
                    announce_app_data: &AGENT_ANNOUNCE,
                    proof: ProofStrategy::ProveAll,
                    link_requests: LinkRequestPolicy::AcceptAll,
                    ratchet: RatchetPolicy::NoRatchets,
                    resource_strategy: ResourceStrategy::AcceptNone,
                    // A request is read whole before anyone is asked who sent
                    // it, so the biggest is bounded here: one file piece and
                    // its header. Unlimited, anyone who could reach this
                    // destination could make the node hold any size.
                    maximum_request_bytes: prns_core::units::ByteLimit::Maximum(MAX_REQUEST_BYTES),
                    request_endpoints: ServeMyRequestEndpoints::Yes,
                };

                let node = PrnsNode::new(PrnsNodeRecipe {
                    // An agent is infrastructure: it carries transit for others,
                    // like the index node, unlike a player's client.
                    transport_identity: Some(secret),
                    remote_control: personal_rns::runtime::RemoteControlNodeSetup::new(
                        personal_rns::remote_control::RemoteControlService::Unavailable,
                    ),
                    pre_configured_destinations: [destination],
                    app_state: state,
                    storage: GrowableHeap,
                    request_endpoints: request_endpoints![ControlEndpoint],
                    interfaces: |node: &PrnsNodeHandle| {
                        game_bridge::relay::attach_interfaces(node, tcp.as_deref(), auto);
                    },
                    persistence: NoPersistence,
                    on_event: |_event, _state| {},
                });
                let handle = node.handle();

                let announcer = handle.clone();
                let _announce_task = tokio::spawn(async move {
                    let mut ticker =
                        tokio::time::interval(std::time::Duration::from_secs(ANNOUNCE_INTERVAL_SECS));
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        if announcer
                            .issue(PrnsCommand::AnnounceNow(AnnounceNow {
                                destination: destination_hash,
                                target: AnnounceTarget::AllInterfaces,
                                app_data: AnnounceAppData::Registered,
                            }))
                            .is_none()
                        {
                            return;
                        }
                    }
                });

                let (stop_tx, stop_rx) = oneshot::channel::<()>();
                if init_tx.send(Ok((stop_tx, handle.clone()))).is_err() {
                    return;
                }
                debug!("agent uplink node running");
                tokio::select! {
                    _ = node.run() => {}
                    _ = stop_rx => {}
                }
            }));
            drop(rt);
            let _ = done_tx.send(());
        })
        .map_err(|e| anyhow!("spawning the agent uplink thread: {e}"))?;

    let (stop_tx, handle) = init_rx
        .await
        .map_err(|_| anyhow!("agent uplink thread died before starting"))??;

    info!(
        destination = %hex::encode(destination_hash.as_bytes()),
        trusted = config.trusted_indexes.len(),
        "agent uplink answering over Reticulum"
    );
    if config.trusted_indexes.is_empty() {
        if untrusting_is_expected {
            info!(
                "agent uplink trusts no index: this node signs in to its controller with the \
                 uplink's identity, and no index drives it over the uplink"
            );
        } else {
            warn!("agent uplink has no trusted indexes; every caller is refused");
        }
    }
    Ok(AgentUplinkNode {
        destination: destination_hash,
        handle,
        stop_tx: Some(stop_tx),
        done: Some(done_rx),
    })
}

/// Run one owner request (`OP_OWNER`) against this node's own routes, as the
/// loopback API would: the route's own checks apply, and the list of what may
/// be asked at all is `owner_route`, asked again here whatever the index said.
pub async fn owner_call(agent: &Arc<Agent>, req: &OwnerReq) -> Result<OwnerResp> {
    if !valid_instance_id(&req.instance_id) {
        return Err(anyhow!("no such instance"));
    }
    if !owner_route(&req.method, &req.path, req.query.as_deref()) {
        return Err(anyhow!("{} {} is not one of the owner's tools carried here", req.method, req.path));
    }
    let (method, uri, body) = owner_target(req);
    let (status, text) = run_local(agent, method, &uri, body.as_ref()).await?;
    Ok(owner_reply(req, status, text))
}

/// Run one request about this node (`OP_NODE`), only from `node_route`, asked
/// again here. Starting an install carries no body: the configured version.
pub async fn node_call(agent: &Arc<Agent>, req: &NodeReq) -> Result<OwnerResp> {
    if !node_route(&req.method, &req.path) {
        return Err(anyhow!("{} {} is not carried here", req.method, req.path));
    }
    let (status, body) = run_local(agent, &req.method, &format!("/{}", req.path), None).await?;
    Ok(OwnerResp { status, body })
}

/// One request against the node's own API, in process, as from loopback.
async fn run_local(agent: &Arc<Agent>, method: &str, uri: &str, body: Option<&serde_json::Value>) -> Result<(u16, String)> {
    use tower::ServiceExt;
    let mut builder = axum::http::Request::builder().method(method).uri(uri).header(axum::http::header::HOST, "127.0.0.1");
    let payload = match body {
        Some(b) => {
            builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
            serde_json::to_vec(b)?
        }
        None => Vec::new(),
    };
    let request = builder.body(axum::body::Body::from(payload)).map_err(|e| anyhow!("building the request: {e}"))?;
    let response = crate::api::router(agent.clone()).oneshot(request).await.map_err(|e| anyhow!("{e}"))?;
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), OWNER_REPLY_MAX)
        .await
        .map_err(|_| anyhow!("the answer is larger than one reply carries"))?;
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    /// The control destination's announce must never decode as a server.
    #[test]
    fn the_control_announce_is_never_a_server_row() {
        assert!(game_bridge::announce::decode(&AGENT_ANNOUNCE).is_err(), "a browser would list it as a server");
        let bytes: &[u8] = std::hint::black_box(&AGENT_ANNOUNCE);
        assert!(std::str::from_utf8(bytes).is_err());
    }

    use super::*;
    use platform_auth::answer_challenge;
    use prns_core::identity::PrivateIdentityMaterial;
    use std::time::{Duration, SystemTime};

    /// A 64-byte Reticulum secret: X25519 secret ‖ Ed25519 secret.
    fn secret(seed: u8) -> PrivateIdentityMaterial {
        PrivateIdentityMaterial::from_slice(&[seed; 64]).unwrap()
    }

    fn t0() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn verifier(seed: u8) -> Mutex<Authenticator> {
        Mutex::new(Authenticator::new(secret(seed).identity_hash()))
    }

    fn audience_of(seed: u8) -> IdentityHash {
        secret(seed).identity_hash()
    }

    /// The whole authorization in one test: a valid signature from an identity
    /// the operator did not list is refused, and the session is burned.
    #[tokio::test]
    async fn an_untrusted_identity_cannot_verify_even_with_a_valid_signature() {
        let auth = verifier(9);
        // The operator trusts somebody else, not the caller.
        let trusted: Vec<IdentityHash> = vec![secret(42).identity_hash()];

        let caller = secret(1);
        let challenge = auth.lock().await.issue_challenge(t0()).unwrap();
        let response = answer_challenge(&challenge, &audience_of(9), &caller).unwrap();

        let result = verify_and_authorize(&auth, &trusted, response, t0()).await;
        assert!(result.is_err());
        assert_eq!(
            auth.lock().await.active_sessions(),
            0,
            "an untrusted identity's session was not burned"
        );
    }

    /// A trusted identity verifies and gets a session that authorizes follow-up
    /// ops.
    #[tokio::test]
    async fn a_trusted_identity_verifies_and_authorizes() {
        let caller = secret(1);
        let auth = verifier(9);
        let trusted = vec![caller.identity_hash()];

        let challenge = auth.lock().await.issue_challenge(t0()).unwrap();
        let response = answer_challenge(&challenge, &audience_of(9), &caller).unwrap();
        let session = verify_and_authorize(&auth, &trusted, response, t0()).await.unwrap();
        assert_eq!(session.identity, hex::encode(caller.identity_hash().as_bytes()));

        // The token authorizes a follow-up op against the same allowlist.
        assert!(authorize(&auth, &trusted, &session.token, t0()).await.is_ok());
    }

    /// The trusted check runs on every op, so the same token stops authorizing
    /// once the identity is no longer in the list. This is the
    /// "removed-from-allowlist mid-session" invariant: nothing caches trust.
    #[tokio::test]
    async fn a_token_stops_authorizing_when_the_identity_leaves_the_allowlist() {
        let caller = secret(1);
        let auth = verifier(9);
        let trusted_with = vec![caller.identity_hash()];
        let trusted_without: Vec<IdentityHash> = vec![];

        let challenge = auth.lock().await.issue_challenge(t0()).unwrap();
        let response = answer_challenge(&challenge, &audience_of(9), &caller).unwrap();
        let session = verify_and_authorize(&auth, &trusted_with, response, t0()).await.unwrap();

        assert!(authorize(&auth, &trusted_with, &session.token, t0()).await.is_ok());
        assert!(
            authorize(&auth, &trusted_without, &session.token, t0()).await.is_err(),
            "a token whose identity left the allowlist still authorized"
        );
    }

    /// A request with no session token is refused, not treated as anonymous.
    #[tokio::test]
    async fn a_request_without_a_session_token_is_refused() {
        let auth = verifier(9);
        let trusted = vec![secret(1).identity_hash()];
        assert!(authorize(&auth, &trusted, "", t0()).await.is_err());
        assert!(authorize(&auth, &trusted, "not-a-token", t0()).await.is_err());
    }

    /// A signature bound to a different agent's audience does not verify here —
    /// re-pinned at the uplink layer, on top of `platform_auth`'s own test.
    #[tokio::test]
    async fn a_signature_for_another_agent_does_not_verify_here() {
        let caller = secret(1);
        let other = verifier(200);
        let challenge = other.lock().await.issue_challenge(t0()).unwrap();
        // The caller signs for the other agent's audience.
        let response = answer_challenge(&challenge, &audience_of(200), &caller).unwrap();

        let this_agent = verifier(201);
        let trusted = vec![caller.identity_hash()];
        let result = verify_and_authorize(&this_agent, &trusted, response, t0()).await;
        assert!(result.is_err());
    }

    /// `parse_identity_hash` accepts the shape `config` validates and rejects
    /// the rest, so a config typo cannot become a silent allowlist miss.
    #[test]
    fn parse_identity_hash_round_trips_a_config_entry() {
        let h = secret(1).identity_hash();
        let hex = hex::encode(h.as_bytes());
        assert_eq!(parse_identity_hash(&hex).unwrap(), h);
        assert!(parse_identity_hash("not-hex").is_err());
        assert!(parse_identity_hash(&hex::encode([0u8; 15])).is_err());
    }
}