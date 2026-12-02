//! Wire protocol framing, bounded deserialization, and client-side query caps.
//!
//! Preserves exact `postcard` enum discriminants and 4-byte little-endian frame
//! prefixes compatible with the `navo-index` named-pipe service.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{Error as DeError, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

/// Maximum permitted frame payload length in bytes (4 MiB), checked before allocating.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Maximum search hits accepted in a single `Response::Hits` frame.
pub const MAX_HITS: usize = 500;

/// Maximum terms permitted in a single search `Request`.
pub const MAX_QUERY_TERMS: usize = 64;

/// Maximum UTF-8 byte length of a `QueryTerm::Name` or `QueryTerm::Path` argument.
pub const MAX_TERM_BYTES: usize = 1024;

/// Maximum extension entries in a `QueryTerm::Ext` term.
pub const MAX_EXT_COUNT: usize = 1024;

/// Maximum joined UTF-8 byte length (including 1-byte separators) of a `QueryTerm::Ext` term.
pub const MAX_EXT_JOINED_BYTES: usize = 1024;

/// Maximum decoded UTF-8 byte length for a hit path.
pub const MAX_HIT_PATH_BYTES: usize = 32_768;

/// Maximum decoded highlight index entries per hit.
pub const MAX_HIT_INDICES: usize = 4_096;

/// Maximum volume status entries accepted in a `Status` frame.
pub const MAX_VOLUMES: usize = 64;

/// Maximum UTF-8 byte length for a volume root string.
pub const MAX_VOLUME_ROOT_BYTES: usize = 1_024;

/// Maximum error messages accepted per volume status entry.
pub const MAX_VOLUME_ERRORS: usize = 64;

/// Maximum UTF-8 byte length per volume error message.
pub const MAX_ERROR_BYTES: usize = 4_096;

/// Maximum UTF-8 byte length for the service build identifier in `Response::VersionV1`.
pub const MAX_BUILD_BYTES: usize = 256;

/// Prefix of the non-fatal "sizes unknown" note; volumes carrying only this note stay healthy.
pub const SIZES_UNKNOWN_PREFIX: &str = "sizes unknown: ";

/// Bit flags carried in [`Hit::flags`].
pub mod hit_flags {
    /// Entry is a directory.
    pub const DIRECTORY: u16 = 1 << 0;
    /// Entry has the hidden attribute.
    pub const HIDDEN: u16 = 1 << 1;
    /// Entry has the system attribute.
    pub const SYSTEM: u16 = 1 << 2;
    /// Entry is a reparse point (junction or symlink).
    pub const REPARSE: u16 = 1 << 3;
}

/// Framing and wire serialization errors.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// Length prefix or serialized payload exceeds [`MAX_FRAME_BYTES`].
    #[error("index pipe frame exceeds 4 MiB")]
    TooLarge,
    /// Frame ended before the 4-byte prefix or declared payload length completed.
    #[error("index pipe frame is truncated")]
    Truncated,
    /// Frame contained bytes past the decoded payload.
    #[error("index pipe frame contains trailing bytes")]
    TrailingBytes,
    /// Outbound query violated client-side term, byte, or control-term limits.
    #[error("index pipe request exceeds client limits")]
    RequestExceedsLimits,
    /// Postcard serialization or bounded deserialization failure.
    #[error("invalid index pipe frame: {0}")]
    Postcard(#[from] postcard::Error),
}

/// Read-only query terms supported by Vane's index client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryTerm {
    /// Match against entry file/folder name (discriminant 0).
    Name(String),
    /// Match against full entry path (discriminant 1).
    Path(String),
    /// Filter by file extensions without leading dots (discriminant 2).
    Ext(Vec<String>),
    /// Query per-volume status with `total_files` (discriminant 5; must be sole term).
    StatusV1,
    /// Handshake querying service protocol revision and build id (discriminant 6; must be sole term).
    VersionV1,
}

/// Outbound request body inside a [`Query`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// Ordered search or control terms.
    pub terms: Vec<QueryTerm>,
}

impl Request {
    /// Construct the `VersionV1` handshake request (sole term).
    #[must_use]
    pub fn version_v1() -> Self {
        Self {
            terms: vec![QueryTerm::VersionV1],
        }
    }

    /// Construct the `StatusV1` status request (sole term).
    #[must_use]
    pub fn status_v1() -> Self {
        Self {
            terms: vec![QueryTerm::StatusV1],
        }
    }

    /// True when this request is a single-term control command (`VersionV1` or `StatusV1`).
    #[must_use]
    pub fn is_control(&self) -> bool {
        matches!(
            self.terms.as_slice(),
            [QueryTerm::VersionV1 | QueryTerm::StatusV1]
        )
    }

    /// Build a search request from raw words and extensions, capping cleanly on UTF-8 boundaries.
    #[must_use]
    pub fn from_search_terms(words: &[String], extensions: &[String]) -> Self {
        let reserve_ext = usize::from(!extensions.is_empty());
        let word_cap = MAX_QUERY_TERMS.saturating_sub(reserve_ext);
        let mut terms: Vec<QueryTerm> = words
            .iter()
            .filter(|word| !word.is_empty())
            .take(word_cap)
            .map(|word| {
                let capped = truncate_utf8(word, MAX_TERM_BYTES).to_owned();
                if capped.contains(['/', '\\']) {
                    QueryTerm::Path(capped)
                } else {
                    QueryTerm::Name(capped)
                }
            })
            .collect();

        if !extensions.is_empty() {
            let capped_exts = cap_extensions(extensions);
            if !capped_exts.is_empty() {
                terms.push(QueryTerm::Ext(capped_exts));
            }
        }

        Self { terms }
    }

    /// Validate client-side request caps matching the service contract.
    #[must_use]
    pub fn is_within_limits(&self) -> bool {
        if self.is_control() {
            return true;
        }
        if self.terms.len() > MAX_QUERY_TERMS {
            return false;
        }
        self.terms.iter().all(term_within_limits)
    }

    /// Validate client-side request caps, returning [`FrameError::RequestExceedsLimits`] on overflow.
    pub fn validate(&self) -> Result<(), FrameError> {
        if self.is_within_limits() {
            Ok(())
        } else {
            Err(FrameError::RequestExceedsLimits)
        }
    }
}

fn term_within_limits(term: &QueryTerm) -> bool {
    match term {
        QueryTerm::Name(text) | QueryTerm::Path(text) => text.len() <= MAX_TERM_BYTES,
        QueryTerm::Ext(extensions) => ext_within_limits(extensions),
        QueryTerm::StatusV1 | QueryTerm::VersionV1 => false,
    }
}

fn ext_within_limits(extensions: &[String]) -> bool {
    if extensions.len() > MAX_EXT_COUNT {
        return false;
    }
    let Some(sum) = extensions
        .iter()
        .try_fold(0usize, |acc, ext| acc.checked_add(ext.len()))
    else {
        return false;
    };
    let separators = extensions.len().saturating_sub(1);
    sum.checked_add(separators)
        .is_some_and(|total| total <= MAX_EXT_JOINED_BYTES)
}

fn cap_extensions(extensions: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for ext in extensions {
        if ext.is_empty() || out.len() >= MAX_EXT_COUNT {
            continue;
        }
        let sep = usize::from(!out.is_empty());
        let Some(next) = used.checked_add(sep).and_then(|v| v.checked_add(ext.len())) else {
            break;
        };
        if next > MAX_EXT_JOINED_BYTES {
            continue;
        }
        used = next;
        out.push(ext.clone());
    }
    out
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Generation-tagged query sent to the service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    /// Request body.
    pub request: Request,
    /// Strictly increasing per-connection generation (starts at 1 for `VersionV1`).
    pub generation: u64,
}

/// One search result returned by the index service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Full entry path reported by the service.
    pub path: String,
    /// Attribute bitmask using [`hit_flags`].
    pub flags: u16,
    /// Relevance score assigned by the service.
    pub score: u32,
    /// Character match highlight indices.
    pub indices: Vec<u32>,
}

impl Hit {
    /// True when the directory bit is set on [`Self::flags`].
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        self.flags & hit_flags::DIRECTORY != 0
    }

    /// True when the reparse-point bit is set on [`Self::flags`].
    #[must_use]
    pub const fn is_reparse(&self) -> bool {
        self.flags & hit_flags::REPARSE != 0
    }
}

/// Per-volume status snapshot reported by the service.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeStatus {
    /// Volume root (for example `C:\`).
    pub root: String,
    /// Live entry count currently indexed for this volume.
    pub entries: u64,
    /// Initial build progress percentage when building, or `None` when settled.
    pub progress: Option<u8>,
    /// Error or diagnostic strings for this volume.
    pub errors: Vec<String>,
    /// Estimated total files when reported via `Response::StatusV1`.
    pub total_files: Option<u64>,
}

impl VolumeStatus {
    /// True when any error means index coverage is incomplete; ignores only `"sizes unknown: "`.
    #[must_use]
    pub fn has_blocking_error(&self) -> bool {
        self.errors
            .iter()
            .any(|error| !error.starts_with(SIZES_UNKNOWN_PREFIX))
    }
}

/// Aggregate index service status across volumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Per-volume status entries.
    pub volumes: Vec<VolumeStatus>,
}

impl Status {
    /// True when any volume reports a blocking error.
    #[must_use]
    pub fn has_blocking_error(&self) -> bool {
        self.volumes.iter().any(VolumeStatus::has_blocking_error)
    }

    /// Total indexed entries summed across all volumes (saturating).
    #[must_use]
    pub fn total_entries(&self) -> u64 {
        self.volumes
            .iter()
            .fold(0u64, |acc, volume| acc.saturating_add(volume.entries))
    }

    /// Lowest active build percentage across volumes, if any volume is building.
    #[must_use]
    pub fn min_building_progress(&self) -> Option<u8> {
        self.volumes.iter().filter_map(|v| v.progress).min()
    }
}

/// Read-only response frames understood by Vane's index client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    /// Ranked search hits for `generation` (discriminant 0).
    Hits {
        /// Query generation this batch belongs to.
        generation: u64,
        /// Ranked hits, capped at [`MAX_HITS`].
        hits: Vec<Hit>,
    },
    /// Volume status accompanying a search reply (discriminant 1).
    Status {
        /// Query generation this status belongs to.
        generation: u64,
        /// Volume status snapshot.
        status: Status,
    },
    /// Detailed status reply carrying `total_files` (discriminant 4).
    StatusV1 {
        /// Query generation this status belongs to.
        generation: u64,
        /// Volume status snapshot with clamped `total_files`.
        status: Status,
    },
    /// Handshake reply carrying service protocol revision and build id (discriminant 5).
    VersionV1 {
        /// Handshake generation (expected to be 1).
        generation: u64,
        /// Service protocol revision.
        revision: u32,
        /// Service build identifier.
        build: String,
    },
}

impl Response {
    /// Generation number carried by this frame.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        match self {
            Self::Hits { generation, .. }
            | Self::Status { generation, .. }
            | Self::StatusV1 { generation, .. }
            | Self::VersionV1 { generation, .. } => *generation,
        }
    }
}

/// Validate and decode a 4-byte little-endian payload length prefix before allocating.
pub fn payload_length(prefix: &[u8]) -> Result<usize, FrameError> {
    let bytes: [u8; 4] = prefix.try_into().map_err(|_| FrameError::Truncated)?;
    let length = usize::try_from(u32::from_le_bytes(bytes)).map_err(|_| FrameError::TooLarge)?;
    if length > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge);
    }
    Ok(length)
}

/// Validate client-side limits and encode a [`Query`] with its 4-byte LE length prefix.
pub fn encode_query(query: &Query) -> Result<Vec<u8>, FrameError> {
    query.request.validate()?;
    let wire = WireQuery {
        request: WireRequest {
            terms: query
                .request
                .terms
                .iter()
                .map(WireQueryTerm::from)
                .collect(),
        },
        generation: query.generation,
    };
    encode_framed(&wire)
}

/// Decode a length-prefixed [`Response`] frame with strict allocation bounds.
pub fn decode_response(frame: &[u8]) -> Result<Response, FrameError> {
    let prefix = frame.get(..4).ok_or(FrameError::Truncated)?;
    let length = payload_length(prefix)?;
    let end = length.checked_add(4).ok_or(FrameError::TooLarge)?;
    let payload = frame.get(4..end).ok_or(FrameError::Truncated)?;
    if frame.len() != end {
        return Err(FrameError::TrailingBytes);
    }
    let (wire, trailing): (WireResponse, &[u8]) = postcard::take_from_bytes(payload)?;
    if !trailing.is_empty() {
        return Err(FrameError::TrailingBytes);
    }
    Response::try_from(wire)
}

fn encode_framed(value: &impl Serialize) -> Result<Vec<u8>, FrameError> {
    let size = postcard::experimental::serialized_size(value)?;
    if size > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge);
    }
    let total = size.checked_add(4).ok_or(FrameError::TooLarge)?;
    let prefix = u32::try_from(size).map_err(|_| FrameError::TooLarge)?;
    let mut frame = vec![0u8; total];
    frame[..4].copy_from_slice(&prefix.to_le_bytes());
    postcard::to_slice(value, &mut frame[4..])?;
    Ok(frame)
}

#[derive(Serialize)]
enum WireQueryTerm<'a> {
    Name(&'a str),
    Path(&'a str),
    Ext(&'a [String]),
    #[expect(dead_code, reason = "preserves postcard enum discriminant 3")]
    ReservedFolderTotalsV1,
    #[expect(dead_code, reason = "preserves postcard enum discriminant 4")]
    ReservedMemoryV1,
    StatusV1,
    VersionV1,
}

impl<'a> From<&'a QueryTerm> for WireQueryTerm<'a> {
    fn from(term: &'a QueryTerm) -> Self {
        match term {
            QueryTerm::Name(text) => Self::Name(text),
            QueryTerm::Path(text) => Self::Path(text),
            QueryTerm::Ext(exts) => Self::Ext(exts),
            QueryTerm::StatusV1 => Self::StatusV1,
            QueryTerm::VersionV1 => Self::VersionV1,
        }
    }
}

#[derive(Serialize)]
struct WireRequest<'a> {
    terms: Vec<WireQueryTerm<'a>>,
}

#[derive(Serialize)]
struct WireQuery<'a> {
    request: WireRequest<'a>,
    generation: u64,
}

struct RejectVariant;

impl<'de> Deserialize<'de> for RejectVariant {
    fn deserialize<D: Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(D::Error::custom("unsupported response variant"))
    }
}

struct BoundedString<const MAX: usize>(String);

struct BoundedStrVisitor<const MAX: usize>;

impl<const MAX: usize> Visitor<'_> for BoundedStrVisitor<MAX> {
    type Value = BoundedString<MAX>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a UTF-8 string of at most {MAX} bytes")
    }

    fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> {
        if value.len() > MAX {
            return Err(E::custom("string length exceeds wire limit"));
        }
        Ok(BoundedString(value.to_owned()))
    }

    fn visit_string<E: DeError>(self, value: String) -> Result<Self::Value, E> {
        if value.len() > MAX {
            return Err(E::custom("string length exceeds wire limit"));
        }
        Ok(BoundedString(value))
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for BoundedString<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(BoundedStrVisitor::<MAX>)
    }
}

struct BoundedVec<T, const MAX: usize>(Vec<T>);

struct BoundedVecVisitor<T, const MAX: usize>(PhantomData<T>);

impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for BoundedVecVisitor<T, MAX> {
    type Value = BoundedVec<T, MAX>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "a sequence of at most {MAX} items")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if let Some(hint) = seq.size_hint()
            && hint > MAX
        {
            return Err(A::Error::custom("sequence length exceeds wire limit"));
        }
        let capacity = seq.size_hint().unwrap_or(0).min(MAX).min(1024);
        let mut items = Vec::with_capacity(capacity);
        while let Some(item) = seq.next_element()? {
            if items.len() >= MAX {
                return Err(A::Error::custom("sequence length exceeds wire limit"));
            }
            items.push(item);
        }
        Ok(BoundedVec(items))
    }
}

impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for BoundedVec<T, MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(BoundedVecVisitor::<T, MAX>(PhantomData))
    }
}

#[derive(Deserialize)]
struct WireHit {
    path: BoundedString<MAX_HIT_PATH_BYTES>,
    flags: u16,
    score: u32,
    indices: BoundedVec<u32, MAX_HIT_INDICES>,
}

impl From<WireHit> for Hit {
    fn from(wire: WireHit) -> Self {
        Self {
            path: wire.path.0,
            flags: wire.flags,
            score: wire.score,
            indices: wire.indices.0,
        }
    }
}

#[derive(Deserialize)]
struct WireVolumeStatus {
    root: BoundedString<MAX_VOLUME_ROOT_BYTES>,
    entries: u64,
    progress: Option<u8>,
    errors: BoundedVec<BoundedString<MAX_ERROR_BYTES>, MAX_VOLUME_ERRORS>,
}

impl From<WireVolumeStatus> for VolumeStatus {
    fn from(wire: WireVolumeStatus) -> Self {
        Self {
            root: wire.root.0,
            entries: wire.entries,
            progress: wire.progress,
            errors: wire.errors.0.into_iter().map(|s| s.0).collect(),
            total_files: None,
        }
    }
}

#[derive(Deserialize)]
struct WireStatus {
    volumes: BoundedVec<WireVolumeStatus, MAX_VOLUMES>,
}

impl From<WireStatus> for Status {
    fn from(wire: WireStatus) -> Self {
        Self {
            volumes: wire.volumes.0.into_iter().map(VolumeStatus::from).collect(),
        }
    }
}

#[derive(Deserialize)]
struct WireStatusV1 {
    status: WireStatus,
    total_files: BoundedVec<Option<u64>, MAX_VOLUMES>,
}

#[derive(Deserialize)]
enum WireResponse {
    Hits {
        generation: u64,
        hits: BoundedVec<WireHit, MAX_HITS>,
    },
    Status {
        generation: u64,
        status: WireStatus,
    },
    ReservedFolderTotalsV1(RejectVariant),
    ReservedMemoryV1(RejectVariant),
    StatusV1 {
        generation: u64,
        status: WireStatusV1,
    },
    VersionV1 {
        generation: u64,
        revision: u32,
        build: BoundedString<MAX_BUILD_BYTES>,
    },
    ReservedStatusV2(RejectVariant),
    ReservedRebuildV1(RejectVariant),
}

impl TryFrom<WireResponse> for Response {
    type Error = FrameError;

    fn try_from(wire: WireResponse) -> Result<Self, Self::Error> {
        match wire {
            WireResponse::Hits { generation, hits } => Ok(Self::Hits {
                generation,
                hits: hits.0.into_iter().map(Hit::from).collect(),
            }),
            WireResponse::Status { generation, status } => Ok(Self::Status {
                generation,
                status: Status::from(status),
            }),
            WireResponse::StatusV1 { generation, status } => {
                let mut decoded = Status::from(status.status);
                if status.total_files.0.len() != decoded.volumes.len() {
                    return Err(FrameError::Postcard(postcard::Error::SerdeDeCustom));
                }
                for (volume, total) in decoded.volumes.iter_mut().zip(status.total_files.0) {
                    volume.total_files = total.map(|count| count.max(volume.entries));
                }
                Ok(Self::StatusV1 {
                    generation,
                    status: decoded,
                })
            }
            WireResponse::VersionV1 {
                generation,
                revision,
                build,
            } => Ok(Self::VersionV1 {
                generation,
                revision,
                build: build.0,
            }),
            WireResponse::ReservedFolderTotalsV1(_)
            | WireResponse::ReservedMemoryV1(_)
            | WireResponse::ReservedStatusV2(_)
            | WireResponse::ReservedRebuildV1(_) => {
                Err(FrameError::Postcard(postcard::Error::SerdeDeCustom))
            }
        }
    }
}
