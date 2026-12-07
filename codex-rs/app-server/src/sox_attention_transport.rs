use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::time::timeout;

use super::Adapter;
use super::Publication;
use super::Snapshot;
use super::Transition;

const VERSION: u8 = 7;
const FEED: u8 = 45;
const FRAME_LIMIT: usize = 16 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(2);
const IO_LIMIT: Duration = Duration::from_millis(700);

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
    Bind {
        backing_id: &'a str,
        owner_pid: u32,
        native_session: &'a str,
        adapter: Adapter,
        epoch: &'a str,
    },
    Snapshot {
        binding: &'a str,
        challenge: &'a str,
        #[serde(flatten)]
        snapshot: &'a Snapshot,
    },
    Event {
        binding: &'a str,
        seq: u64,
        turn_id: &'a str,
        event: &'a Transition,
    },
}

#[derive(Deserialize)]
struct Capability {
    #[serde(default)]
    attention_feed_v1: bool,
}

#[derive(Deserialize)]
struct Bound {
    ok: bool,
    binding: Option<String>,
    challenge: Option<String>,
}

#[derive(Deserialize)]
struct Receipt {
    ok: bool,
    seq: Option<u64>,
    reason: Option<Refusal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    Unsupported,
    Unbound,
    Retired,
    Conflict,
    NeedSnapshot,
    Limit,
    Unavailable,
}

pub(super) async fn publish(
    socket: PathBuf,
    backing: String,
    adapter: Adapter,
    session: String,
    mut state: watch::Receiver<Publication>,
) {
    let epoch = uuid::Uuid::now_v7().to_string();
    let mut immediately_rebind = true;
    loop {
        if state.has_changed().is_err() {
            return;
        }
        let result = connection(&socket, &backing, adapter, &session, &epoch, &mut state).await;
        match result {
            Ok(ConnectionEnd::Closed) => return,
            Ok(ConnectionEnd::Rebind) if immediately_rebind => {
                immediately_rebind = false;
                continue;
            }
            Ok(ConnectionEnd::Rebind | ConnectionEnd::Retry) => {}
            Err(error) => tracing::debug!(kind = ?error.kind(), "Sox attention feed disconnected"),
        }
        tokio::time::sleep(HEARTBEAT).await;
        immediately_rebind = true;
    }
}

enum ConnectionEnd {
    Closed,
    Rebind,
    Retry,
}

async fn connection(
    path: &std::path::Path,
    backing: &str,
    adapter: Adapter,
    session: &str,
    epoch: &str,
    state: &mut watch::Receiver<Publication>,
) -> io::Result<ConnectionEnd> {
    let mut stream = timeout(IO_LIMIT, UnixStream::connect(path)).await??;
    let version: Capability = exchange(&mut stream, VERSION, &serde_json::json!({})).await?;
    if !version.attention_feed_v1 {
        return Ok(ConnectionEnd::Closed);
    }
    let bound: Bound = exchange(
        &mut stream,
        FEED,
        &Request::Bind {
            backing_id: backing,
            owner_pid: std::process::id(),
            native_session: session,
            adapter,
            epoch,
        },
    )
    .await?;
    let (Some(binding), Some(challenge)) = (bound.binding, bound.challenge) else {
        return Ok(ConnectionEnd::Retry);
    };
    if !bound.ok || !super::valid_id(&binding) || !super::valid_id(&challenge) {
        return Ok(ConnectionEnd::Retry);
    }
    let mut accepted = None::<u64>;
    let mut heartbeat = true;
    let mut snapshot_retry = false;
    loop {
        // The first borrow is after the broker issued the challenge. Native
        // transitions publish under the request-table lock preceding this read.
        let publication = state.borrow_and_update().clone();
        if !publication.complete {
            return Ok(ConnectionEnd::Retry);
        }
        let snapshot = &publication.snapshot;
        let message = match (&publication.event, &snapshot.turn_id) {
            (Some(event), Some(turn_id))
                if !heartbeat
                    && accepted.and_then(|seq| seq.checked_add(1)) == Some(snapshot.seq) =>
            {
                Request::Event {
                    binding: &binding,
                    seq: snapshot.seq,
                    turn_id,
                    event,
                }
            }
            _ => Request::Snapshot {
                binding: &binding,
                challenge: &challenge,
                snapshot,
            },
        };
        let receipt: Receipt = exchange(&mut stream, FEED, &message).await?;
        if !receipt.ok {
            match receipt.reason {
                Some(Refusal::Unbound) => return Ok(ConnectionEnd::Rebind),
                Some(Refusal::Retired) => return Ok(ConnectionEnd::Closed),
                Some(Refusal::NeedSnapshot) if !snapshot_retry => {
                    snapshot_retry = true;
                    heartbeat = true;
                    continue;
                }
                _ => return Ok(ConnectionEnd::Retry),
            }
        }
        if receipt.seq != Some(snapshot.seq) {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        accepted = receipt.seq;
        snapshot_retry = false;
        heartbeat = tokio::select! {
            changed = state.changed() => {
                if changed.is_err() {
                    return Ok(ConnectionEnd::Closed);
                }
                false
            }
            () = tokio::time::sleep(HEARTBEAT) => true,
        };
    }
}

async fn exchange<T: Serialize, R: serde::de::DeserializeOwned>(
    stream: &mut UnixStream,
    method: u8,
    request: &T,
) -> io::Result<R> {
    let body = serde_json::to_vec(request)?;
    if body.len() > FRAME_LIMIT {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    timeout(IO_LIMIT, async {
        let length = u32::try_from(body.len() + 1).map_err(io::Error::other)?;
        stream.write_u32(length).await?;
        stream.write_u8(method).await?;
        stream.write_all(&body).await?;
        let response_length = stream.read_u32().await? as usize;
        if !(1..=FRAME_LIMIT + 1).contains(&response_length) || stream.read_u8().await? != method {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let mut response = vec![0; response_length - 1];
        stream.read_exact(&mut response).await?;
        Ok(serde_json::from_slice(&response)?)
    })
    .await?
}
