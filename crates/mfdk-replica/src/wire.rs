//! What voters send each other: frames, `Hello` and the messages of the
//! control and transfer channels.
//!
//! A frame is a 4-byte little-endian length followed by that many bytes of
//! postcard. The store writes its records in the same frames, and so is
//! `Hello` sent. Every frame after `Hello` carries the sender's group
//! epoch in its header, between the length and the body, so a frame of
//! another epoch is refused before its body is decoded:
//!
//! ```text
//! Hello                 | len u32 LE | postcard                    |
//! every later frame     | len u32 LE | epoch u64 LE | postcard     |
//!                         len counts the postcard bytes; epoch 0 is none
//! ```

use std::io;

use openraft::error::{InstallSnapshotError, RaftError};
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::entry::{Envelope, Stamp};
use crate::join::{CoreHead, CoreRefused, CoreRequest};
use crate::leader::Forward;
use crate::{Error, NodeId, TypeConfig};

/// The largest frame either side writes or reads. A snapshot or a core
/// travels in chunks of [`SNAPSHOT_CHUNK`] bytes, well below it.
pub const MAX_FRAME: usize = 4 << 20;

/// The snapshot and core chunk size on the transfer channel.
pub const SNAPSHOT_CHUNK: usize = 1 << 20;

/// The wire versions this build speaks. Version 3 numbers the processes of a
/// voter in its reports and their echoes, without which the fence proves
/// nothing over a restart, so this build speaks no version before it.
pub const WIRE: Wire = Wire { min: 3, max: 3 };

/// An inclusive range of wire versions.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wire {
    pub min: u16,
    pub max: u16,
}

/// The first frame on every connection, from each side, read before any
/// wire version is agreed. A later wire version only appends fields to it.
/// postcard ignores the bytes after the fields it reads, so every build
/// reads `node`, `wire` and `digests` from any later build's `Hello`. An
/// older peer's `Hello` ends before an appended field, and postcard fails
/// on a struct cut short, so the build that appends a field decodes it from
/// the bytes after the old ones itself: [`read_hello`] and [`write_hello`]
/// carry `seat` that way.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub node: NodeId,
    pub wire: Wire,
    /// Per command, the digest this build knows it under.
    pub digests: Vec<(String, [u8; 32])>,
    /// The sender's slot: an engine's ordinal, or `w`.
    pub slot: String,
    /// When the sender's incarnation started, on its TAI clock in ns.
    pub incarnation_seq: u64,
    /// What `node` derives from; none from a build before wire version 2.
    #[serde(skip)]
    pub seat: Option<Seat>,
}

/// The instance, slot and incarnation a voter's node id derives from, by
/// [`crate::node_id`]. A peer checks them against the slot its
/// certificate names.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub cluster: String,
    pub slot: String,
    pub incarnation: u64,
}

/// The highest wire version both ranges hold.
///
/// ```
/// use mfdk_replica::wire::{Wire, negotiate};
/// let v1_2 = Wire { min: 1, max: 2 };
/// assert_eq!(negotiate(v1_2, Wire { min: 2, max: 3 }).unwrap(), 2);
/// assert!(negotiate(v1_2, Wire { min: 3, max: 4 }).is_err());
/// ```
pub fn negotiate(ours: Wire, theirs: Wire) -> Result<u16, Error> {
    let version = ours.max.min(theirs.max);
    if version >= ours.min.max(theirs.min) {
        Ok(version)
    } else {
        Err(Error::NoCommonWire { ours, theirs })
    }
}

/// A call on the control channel (`Vote`, `Append`) or the transfer channel
/// (`Snapshot`, `Core`).
#[derive(Serialize, Deserialize, Debug)]
pub enum Call {
    Vote(VoteRequest<NodeId>),
    Append(AppendEntriesRequest<TypeConfig>),
    Snapshot(InstallSnapshotRequest<TypeConfig>),
    Core(CoreRequest),
    /// A command the receiving replica forwards to the leader.
    Command(Envelope),
}

/// The answer to a [`Call`] of the same kind. A `Core` call takes several:
/// `Core`, then, unless refused, `CoreChunk`s of at most
/// [`SNAPSHOT_CHUNK`] bytes that hold the core's bytes in order.
#[derive(Serialize, Deserialize, Debug)]
pub enum Answer {
    Vote(Result<VoteResponse<NodeId>, RaftError<NodeId>>),
    Append(Result<AppendEntriesResponse<NodeId>, RaftError<NodeId>>),
    Snapshot(Result<InstallSnapshotResponse<NodeId>, RaftError<NodeId, InstallSnapshotError>>),
    Core(Result<CoreHead, CoreRefused>),
    CoreChunk(Vec<u8>),
    /// The command's stamp, or why it got none.
    Command(Result<Stamp, Forward>),
}

/// A [`Call`] with the id its [`Response`] carries back.
#[derive(Serialize, Deserialize, Debug)]
pub struct Request {
    pub id: u64,
    pub call: Call,
}

/// Carries the id of the [`Request`] it answers, so answers may come in
/// any order.
#[derive(Serialize, Deserialize, Debug)]
pub struct Response {
    pub id: u64,
    pub answer: Answer,
}

/// The epoch a frame header names when its sender holds no group epoch:
/// a fresh replica's. Every epoch a group is formed under is above it.
pub const NO_EPOCH: u64 = 0;

/// The bytes of an epoch frame's header.
pub const HEADER: usize = 12;

/// Encodes `value` as one frame of group epoch `epoch`.
///
/// ```
/// use mfdk_replica::wire::{decode, epoch_frame};
/// let buf = epoch_frame(9, &7u64).unwrap();
/// assert_eq!(u64::from_le_bytes(buf[4..12].try_into().unwrap()), 9);
/// assert_eq!(decode::<u64>(&buf[12..]).unwrap(), 7);
/// ```
pub fn epoch_frame<T: Serialize>(epoch: u64, value: &T) -> io::Result<Vec<u8>> {
    let body = postcard::to_stdvec(value).map_err(invalid)?;
    if body.len() > MAX_FRAME {
        return Err(invalid(format!("frame of {} bytes", body.len())));
    }
    let mut buf = Vec::with_capacity(HEADER + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&epoch.to_le_bytes());
    buf.extend_from_slice(&body);
    Ok(buf)
}

/// Writes `value` as one frame of group epoch `epoch` and flushes it.
pub async fn write_epoch_frame<W, T>(w: &mut W, epoch: u64, value: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    w.write_all(&epoch_frame(epoch, value)?).await?;
    w.flush().await
}

/// Reads one epoch frame and returns its epoch and its body, not decoded.
/// A frame longer than [`MAX_FRAME`] is refused before its body is read.
pub async fn read_epoch_frame<R>(r: &mut R) -> io::Result<(u64, Vec<u8>)>
where
    R: AsyncRead + Unpin,
{
    let len = r.read_u32_le().await? as usize;
    if len > MAX_FRAME {
        return Err(invalid(format!("frame of {len} bytes")));
    }
    let epoch = r.read_u64_le().await?;
    let mut body = vec![0; len];
    r.read_exact(&mut body).await?;
    Ok((epoch, body))
}

/// Decodes the body of a frame.
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    postcard::from_bytes(body).map_err(invalid)
}

/// Encodes `value` as one frame.
///
/// ```
/// use mfdk_replica::wire::{frame, unframe};
/// let buf = frame(&(7u64, "seven")).unwrap();
/// let (value, used) = unframe::<(u64, String)>(&buf).unwrap();
/// assert_eq!(value.unwrap(), (7, "seven".to_string()));
/// assert_eq!(used, buf.len());
/// ```
pub fn frame<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let buf = framed(value)?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        return Err(invalid(format!("frame of {len} bytes")));
    }
    Ok(buf)
}

/// As [`frame`], of any length its prefix holds: for a file, which
/// [`unframe`] reads whole.
pub(crate) fn framed<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let body = postcard::to_stdvec(value).map_err(invalid)?;
    let len = u32::try_from(body.len()).map_err(invalid)?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&body);
    Ok(buf)
}

/// Decodes the frame at the start of `buf` and returns its value and length,
/// or `None` when `buf` holds less than one whole frame.
pub fn unframe<T: DeserializeOwned>(buf: &[u8]) -> Option<(io::Result<T>, usize)> {
    let len = u32::from_le_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let body = buf.get(4..4 + len)?;
    Some((postcard::from_bytes(body).map_err(invalid), 4 + len))
}

/// Writes `value` as one frame and flushes it.
pub async fn write_frame<W, T>(w: &mut W, value: &T) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    w.write_all(&frame(value)?).await?;
    w.flush().await
}

/// Reads one frame and decodes it. A frame longer than [`MAX_FRAME`] is
/// refused before its body is read.
#[cfg(test)]
async fn read_frame<R, T>(r: &mut R) -> io::Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    postcard::from_bytes(&read_body(r).await?).map_err(invalid)
}

async fn read_body<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<u8>> {
    let len = r.read_u32_le().await? as usize;
    if len > MAX_FRAME {
        return Err(invalid(format!("frame of {len} bytes")));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).await?;
    Ok(body)
}

/// Writes `hello` as one frame, its seat after the older fields.
pub async fn write_hello<W: AsyncWrite + Unpin>(w: &mut W, hello: &Hello) -> io::Result<()> {
    match &hello.seat {
        Some(seat) => write_frame(w, &(hello, seat)).await,
        None => write_frame(w, hello).await,
    }
}

/// Reads a `Hello` and the seat after its older fields, if any.
pub async fn read_hello<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Hello> {
    let body = read_body(r).await?;
    let (mut hello, rest) = postcard::take_from_bytes::<Hello>(&body).map_err(invalid)?;
    if !rest.is_empty() {
        hello.seat = Some(postcard::from_bytes(rest).map_err(invalid)?);
    }
    Ok(hello)
}

fn invalid(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use openraft::error::Fatal;
    use openraft::{CommittedLeaderId, Entry, EntryPayload, LogId, SnapshotMeta, Vote};

    use super::*;

    // The library chart hands the running set's gate what this build speaks
    // and reads, so a change of either changes the chart too.
    #[test]
    fn the_charts_gate_names_this_builds_formats() {
        let own = crate::FORMATS;
        let gate = include_str!("../../../chart/mfdk-chart/templates/_gate.tpl");
        for arg in [
            format!("            - --wire={}-{}\n", own.wire.0, own.wire.1),
            format!("            - --snapshot={}\n", own.snapshot),
        ] {
            assert!(gate.contains(&arg), "_gate.tpl lacks {arg}");
        }
    }

    const fn wire(min: u16, max: u16) -> Wire {
        Wire { min, max }
    }

    #[test]
    fn negotiation_takes_the_highest_common_version() {
        assert_eq!(negotiate(wire(1, 2), wire(2, 3)).unwrap(), 2);
        assert_eq!(negotiate(wire(2, 3), wire(1, 2)).unwrap(), 2);
        assert_eq!(negotiate(wire(1, 1), wire(1, 1)).unwrap(), 1);
    }

    #[test]
    fn no_common_version_is_refused_with_exit_78() {
        let err = negotiate(wire(1, 2), wire(3, 4)).unwrap_err();
        assert!(matches!(err, Error::NoCommonWire { .. }));
        assert_eq!(err.exit_code(), 78);
        assert!(negotiate(wire(3, 4), wire(1, 2)).is_err());
    }

    fn round_trip<T: Serialize + DeserializeOwned + Debug>(value: &T) -> T {
        let buf = frame(value).unwrap();
        let (decoded, used) = unframe::<T>(&buf).unwrap();
        assert_eq!(used, buf.len());
        decoded.unwrap()
    }

    fn log_id(term: u64, index: u64) -> LogId<NodeId> {
        LogId::new(CommittedLeaderId::new(term, 1), index)
    }

    // postcard is not self-describing: a type whose serde attributes need a
    // self-describing format would encode and then fail to decode.
    #[test]
    fn every_message_survives_postcard() {
        let hello = Hello {
            slot: String::new(),
            incarnation_seq: 0,
            node: 7,
            wire: WIRE,
            digests: vec![("gain".into(), [9; 32])],
            seat: None,
        };
        assert_eq!(round_trip(&hello), hello);

        let vote = Vote::new(3, 1);
        let entry = Entry::<TypeConfig> {
            log_id: log_id(3, 4),
            payload: EntryPayload::Normal(b"body".to_vec()),
        };
        let calls = [
            Call::Vote(VoteRequest::new(vote, Some(log_id(2, 3)))),
            Call::Append(AppendEntriesRequest {
                vote,
                prev_log_id: Some(log_id(3, 3)),
                entries: vec![entry],
                leader_commit: Some(log_id(3, 3)),
            }),
            Call::Snapshot(InstallSnapshotRequest {
                vote,
                meta: SnapshotMeta {
                    last_log_id: Some(log_id(3, 4)),
                    last_membership: Default::default(),
                    snapshot_id: "3-4-1".into(),
                },
                offset: 0,
                data: vec![1, 2, 3],
                done: true,
            }),
        ];
        for call in calls {
            let request = Request { id: 5, call };
            let decoded = round_trip(&request);
            assert_eq!(format!("{decoded:?}"), format!("{request:?}"));
        }

        let fatal = Fatal::<NodeId>::Stopped;
        let answers = [
            Answer::Vote(Ok(VoteResponse::new(vote, Some(log_id(3, 4)), true))),
            Answer::Append(Ok(AppendEntriesResponse::Conflict)),
            Answer::Append(Err(RaftError::Fatal(fatal.clone()))),
            Answer::Snapshot(Ok(InstallSnapshotResponse { vote })),
            Answer::Snapshot(Err(RaftError::Fatal(fatal))),
        ];
        for answer in answers {
            let response = Response { id: 5, answer };
            let decoded = round_trip(&response);
            assert_eq!(format!("{decoded:?}"), format!("{response:?}"));
        }
    }

    #[test]
    fn a_hello_with_fields_appended_reads_as_this_build_s() {
        let hello = Hello {
            slot: String::new(),
            incarnation_seq: 0,
            node: 7,
            wire: WIRE,
            digests: vec![("gain".into(), [9; 32])],
            seat: None,
        };
        let later = frame(&(hello.clone(), "a field appended later", 5u32)).unwrap();
        let (read, _) = unframe::<Hello>(&later).unwrap();
        assert_eq!(read.unwrap(), hello);

        // The other way round, a field appended to the struct does not
        // decode from an older Hello.
        let older = frame(&hello).unwrap();
        assert!(unframe::<(Hello, u32)>(&older).unwrap().0.is_err());
    }

    #[tokio::test]
    async fn a_seat_travels_after_the_older_fields() {
        let mut hello = Hello {
            slot: "0".into(),
            incarnation_seq: 5,
            node: 7,
            wire: WIRE,
            digests: vec![("gain".into(), [9; 32])],
            seat: None,
        };
        let mut buf = Vec::new();
        write_hello(&mut buf, &hello).await.unwrap();
        assert_eq!(read_hello(&mut &buf[..]).await.unwrap(), hello);

        hello.seat = Some(Seat {
            cluster: "ns/set".into(),
            slot: "1".into(),
            incarnation: 9,
        });
        let mut buf = Vec::new();
        write_hello(&mut buf, &hello).await.unwrap();
        assert_eq!(read_hello(&mut &buf[..]).await.unwrap(), hello);
        // A build before the seat reads the older fields of this one's.
        let older: Hello = read_frame(&mut &buf[..]).await.unwrap();
        assert_eq!(older.node, 7);
        assert_eq!(older.seat, None);
    }

    #[test]
    fn a_partial_frame_is_not_a_frame() {
        let buf = frame(&Hello {
            slot: String::new(),
            incarnation_seq: 0,
            node: 1,
            wire: WIRE,
            digests: vec![],
            seat: None,
        })
        .unwrap();
        for cut in 0..buf.len() {
            assert!(unframe::<Hello>(&buf[..cut]).is_none(), "cut at {cut}");
        }
    }

    #[tokio::test]
    async fn an_oversized_frame_is_refused_on_both_sides() {
        let big = vec![0u8; MAX_FRAME + 1];
        assert_eq!(frame(&big).unwrap_err().kind(), io::ErrorKind::InvalidData);

        let header = ((MAX_FRAME + 1) as u32).to_le_bytes();
        let err = read_frame::<_, Vec<u8>>(&mut &header[..])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
