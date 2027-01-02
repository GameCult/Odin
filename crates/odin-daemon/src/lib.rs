//! Deterministic Odin authority for runtime-topology correlation.
//!
//! This library owns no listener or lifecycle loop. Callers provide Idunn's
//! read-only projection, a trusted receive time with any service-owned
//! presence, and narrow clock/store/signer implementations.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use cultcache_rs::{
    CultCacheEnvelope, CultCacheExpectedEnvelope, DatabaseEntry, SingleFileMessagePackBackingStore,
};
use cultnet_rs::{
    GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA, GAMECULT_RUNTIME_PRESENCE_HEALTH_SIGNING_PURPOSE,
    GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA, GameCultRuntimePresenceHealthRecord,
    GameCultServiceTrustAnchorRecord, IDUNN_EXPECTED_INCARNATION_SCHEMA,
    IDUNN_PROCESS_WRITE_LEASE_SCHEMA, IDUNN_RUNTIME_ACTIVATION_SCHEMA, IdunnExpectedDependency,
    IdunnExpectedIncarnationRecord, IdunnProcessWriteLeaseRecord, IdunnRuntimeActivationPurpose,
    IdunnRuntimeActivationRecord, IdunnServiceIdentity, ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA,
    OdinRuntimeDependencyEvidence, OdinRuntimeTopologyCorrelationPurpose,
    OdinRuntimeTopologyCorrelationRecord, OdinTopologyAuthenticationContext,
    OdinTopologyDisagreement, OdinTopologyIdentity, RuntimePresenceAuthenticationContext,
    ServiceIdentitySignature, ServiceIdentitySigner, ServiceIdentityTrustAnchor,
    authenticate_odin_runtime_topology_correlation, authenticate_runtime_presence_claim,
    correlate_runtime_presence_claim, verify_runtime_authority, verify_service_identity_signature,
    verify_service_identity_signature_with_public_key,
};

const CAS_ATTEMPTS: usize = 8;

/// Odin's durable high-water mark for one target's correlation sequence.
///
/// The correlation's `publisher_sequence` must strictly increase for as long as
/// Idunn remembers this target, because Idunn refuses a sequence it has already
/// seen -- that refusal is what stops an old signed correlation being replayed
/// at it.
///
/// Deriving the next value from the stored correlation alone cannot uphold
/// that: withdrawing a correlation takes the counter with it, and the next one
/// starts at 1 again. Idunn then refuses every correlation until the count
/// climbs past the old mark, and since the refusal is what withdraws the
/// correlation, it never gets the chance -- a deadlock that tightens with every
/// attempt. Worse, while the count is low, a replayed correlation from before
/// the withdrawal outranks the genuine one, which is precisely the attack the
/// check exists to prevent.
///
/// So the mark lives in its own record, which withdrawal does not remove.
const TOPOLOGY_PUBLISHER_WATERMARK_TYPE: &str = "odin.topology_publisher_watermark";
const TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA: &str = "odin.topology_publisher_watermark.v1";

/// Odin's durable admitted-activation provenance for one incarnation's stored
/// presence record. Written atomically alongside each admitted presence and
/// preserved across `Stale`/`Expired` refreshes and correlation withdrawal so
/// tampering a stored presence can never clear current-activation provenance
/// and roll back `publisher_sequence`.
const TOPOLOGY_ADMITTED_ACTIVATION_TYPE: &str = "odin.topology_admitted_activation";
const TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA: &str = "odin.topology_admitted_activation.v1";
const TOPOLOGY_ADMITTED_ACTIVATION_DOMAIN: &[u8] = b"odin.topology_admitted_activation.v1\0";
const TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA: &str = "odin.topology_admitted_activation.v2";
const TOPOLOGY_ADMITTED_ACTIVATION_SET_DOMAIN: &[u8] = b"odin.topology_admitted_activation.v2\0";

#[derive(Clone, Copy, Debug)]
pub struct AuthenticationPolicy {
    pub presence_maximum_age_millis: u64,
    pub presence_maximum_future_skew_millis: u64,
    pub correlation_maximum_age_millis: u64,
    pub correlation_maximum_future_skew_millis: u64,
}

impl Default for AuthenticationPolicy {
    fn default() -> Self {
        Self {
            presence_maximum_age_millis: 30_000,
            presence_maximum_future_skew_millis: 5_000,
            correlation_maximum_age_millis: 30_000,
            correlation_maximum_future_skew_millis: 5_000,
        }
    }
}

pub trait Clock {
    fn now_unix_millis(&self) -> Result<u64>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_millis(&self) -> Result<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock predates the Unix epoch")?
            .as_millis()
            .try_into()
            .context("system clock does not fit the topology timestamp")
    }
}

/// One exact Idunn-owned projection. The service anchor is provider lookup
/// material selected by Expected; it is not runtime observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdunnRuntimeProjection {
    pub expected: IdunnExpectedIncarnationRecord,
    pub provider_anchor: Option<GameCultServiceTrustAnchorRecord>,
    pub activation: Option<IdunnRuntimeActivationRecord>,
    pub current_lease: Option<IdunnProcessWriteLeaseRecord>,
}

impl IdunnRuntimeProjection {
    pub fn validate(&self) -> Result<()> {
        self.expected.validate()?;
        if let Some(anchor) = &self.provider_anchor {
            anchor.validate()?;
        }
        if let Some(activation) = &self.activation {
            activation.validate()?;
        }
        if let Some(lease) = &self.current_lease {
            lease.validate()?;
        }
        Ok(())
    }
}

/// One incarnation of one target: the unit every projection, presence, and
/// correlation record is keyed by.
///
/// A target has more than one incarnation while it is being replaced: the
/// admitted incumbent and the sealed candidate coexist, and both are real.
/// Keying by target alone made the projection a single slot the two fought
/// over, and whichever Idunn wrote last decided who the other one was. The
/// Expected digest is the identity; the target is a namespace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct IncarnationRef {
    pub target: String,
    pub expected_sha256: String,
}

impl IncarnationRef {
    pub fn new(target: impl Into<String>, expected_sha256: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            expected_sha256: expected_sha256.into(),
        }
    }

    pub fn of(expected: &IdunnExpectedIncarnationRecord) -> Result<Self> {
        Ok(Self::new(
            expected.target.clone(),
            expected.canonical_sha256()?,
        ))
    }

    /// The CultCache key under which this incarnation's records are stored, in
    /// Idunn's projection and in Odin's own store alike.
    pub fn key(&self) -> String {
        incarnation_key(&self.target, &self.expected_sha256)
    }

    /// Inverse of [`IncarnationRef::key`]; `None` for a key of another shape.
    pub fn parse_key(key: &str) -> Option<Self> {
        let (target, expected_sha256) = key.split_once('@')?;
        if target.is_empty() || !is_sha256_digest(expected_sha256) {
            return None;
        }
        Some(Self::new(target, expected_sha256))
    }
}

pub fn incarnation_key(target: &str, expected_sha256: &str) -> String {
    format!("{target}@{expected_sha256}")
}

pub trait IdunnProjectionSource {
    /// Every incarnation Idunn currently projects for one target.
    fn projections(&self, target: &str) -> Result<Vec<IdunnRuntimeProjection>>;

    /// Distinguishes an absent projection file (transient I/O) from a present
    /// projection file that no longer projects `incarnation` (authoritative
    /// withdrawal). Required on every implementation so callers never silently
    /// collapse `FileAbsent` into `IncarnationAbsent`.
    fn lookup_projection_state(&self, incarnation: &IncarnationRef) -> Result<ProjectionLookup>;

    /// One exact incarnation, or `None` when Idunn projects nothing for it or
    /// the projection file is absent.
    fn projection(&self, incarnation: &IncarnationRef) -> Result<Option<IdunnRuntimeProjection>> {
        match self.lookup_projection_state(incarnation)? {
            ProjectionLookup::FileAbsent | ProjectionLookup::IncarnationAbsent => Ok(None),
            ProjectionLookup::Present(projection) => Ok(Some(*projection)),
        }
    }
}

/// Read-only adapter for the atomic projection file published by Idunn.
pub struct CultCacheIdunnProjectionSource {
    path: PathBuf,
}

/// Outcome of looking up one incarnation from a single snapshot read of
/// Idunn's projection file, avoiding a second filesystem check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectionLookup {
    /// The projection file did not exist (`ErrorKind::NotFound`) during the read.
    FileAbsent,
    /// The projection file was read and parsed, and does not project the
    /// requested incarnation.
    IncarnationAbsent,
    /// The projection file projected the requested incarnation.
    Present(Box<IdunnRuntimeProjection>),
}

impl CultCacheIdunnProjectionSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Look up one incarnation in a single snapshot read, distinguishing a
    /// missing projection file from a present file that omits the incarnation.
    pub fn lookup_projection(&self, incarnation: &IncarnationRef) -> Result<ProjectionLookup> {
        let Some(entries) = self.entries()? else {
            return Ok(ProjectionLookup::FileAbsent);
        };
        let Some(envelope) = unique_envelope(
            &entries,
            IdunnExpectedIncarnationRecord::TYPE,
            &incarnation.key(),
        )?
        else {
            return Ok(ProjectionLookup::IncarnationAbsent);
        };
        let anchor = provider_anchor(&entries, &incarnation.target)?;
        assemble_projection(&entries, anchor, envelope, incarnation)
            .map(|projection| ProjectionLookup::Present(Box::new(projection)))
    }
}

impl IdunnProjectionSource for CultCacheIdunnProjectionSource {
    fn projections(&self, target: &str) -> Result<Vec<IdunnRuntimeProjection>> {
        let Some(entries) = self.entries()? else {
            return Ok(Vec::new());
        };
        let anchor = provider_anchor(&entries, target)?;
        // A record keyed by anything but its own incarnation key is not this
        // contract's. That includes the target-keyed single slot the previous
        // projection used; an Idunn still writing that shape projects nothing
        // this reader will act on, rather than something it will misread.
        let mut projections = Vec::new();
        let mut seen_incarnations = BTreeSet::new();
        for envelope in &entries {
            if envelope.r#type != IdunnExpectedIncarnationRecord::TYPE {
                continue;
            }
            let Some(incarnation) = IncarnationRef::parse_key(&envelope.key) else {
                continue;
            };
            if incarnation.target != target {
                continue;
            }
            if !seen_incarnations.insert(incarnation.key()) {
                bail!(
                    "CultCache identity ({}, {}) is ambiguous: duplicate envelopes",
                    envelope.r#type,
                    envelope.key
                );
            }
            projections.push(assemble_projection(
                &entries,
                anchor.clone(),
                envelope,
                &incarnation,
            )?);
        }
        projections.sort_by_key(|projection| projection.expected.incarnation_id.clone());
        Ok(projections)
    }

    /// Only the named incarnation's own records are decoded: an undecodable
    /// record under another incarnation's key is that incarnation's fault, and
    /// never makes this one unreadable.
    fn lookup_projection_state(&self, incarnation: &IncarnationRef) -> Result<ProjectionLookup> {
        self.lookup_projection(incarnation)
    }
}

/// Open `path` strictly as a non-symlink regular file without TOCTOU between
/// metadata inspection and opening. Returns `Ok(None)` exclusively on
/// `ErrorKind::NotFound`.
///
/// On Unix, opens directly with `O_NOFOLLOW | O_NONBLOCK` so symlinks (dangling,
/// unreadable, FIFO, or hardlink-aliased) are atomically rejected by the kernel
/// (`ELOOP`) and FIFOs can never stall the serving loop.
fn open_verified_regular_file(path: &Path) -> Result<Option<std::fs::File>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                bail!("path {} is not a regular file", path.display());
            }
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context(format!("opening {}", path.display()))
                );
            }
        };
        let fd_meta = file.metadata().map_err(|error| {
            anyhow::Error::new(error).context(format!("statting {}", path.display()))
        })?;
        ensure!(
            fd_meta.file_type().is_file(),
            "path {} is not a regular file",
            path.display()
        );
        Ok(Some(file))
    }
    #[cfg(not(unix))]
    {
        for _ in 0..3 {
            let link_meta = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(
                        anyhow::Error::new(error).context(format!("inspecting {}", path.display()))
                    );
                }
            };
            ensure!(
                link_meta.file_type().is_file(),
                "path {} is not a regular file",
                path.display()
            );
            let file = match std::fs::File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(
                        anyhow::Error::new(error).context(format!("opening {}", path.display()))
                    );
                }
            };
            let fd_meta = file.metadata().map_err(|error| {
                anyhow::Error::new(error).context(format!("statting {}", path.display()))
            })?;
            ensure!(
                fd_meta.file_type().is_file(),
                "path {} is not a regular file",
                path.display()
            );
            return Ok(Some(file));
        }
        Err(anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            format!("path {} was replaced concurrently during open", path.display()),
        )))
    }
}

/// Returns `Ok(false)` only when `symlink_metadata(path)` reports
/// `ErrorKind::NotFound`, `Ok(true)` when `path` is a regular file, and `Err`
/// on any other metadata failure (`EACCES`, `ELOOP`, `ENOTDIR`, `EIO`) or
/// non-regular file type (directory, symlink, FIFO, device).
pub fn regular_file_exists(path: &Path) -> Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!("inspecting {}", path.display())));
        }
    };
    ensure!(
        metadata.file_type().is_file(),
        "path {} is not a regular file",
        path.display()
    );
    Ok(true)
}

/// Reads `path` as a snapshot only when `path` is a regular file. Returns
/// `Ok(None)` exclusively on `ErrorKind::NotFound`.
///
/// On Linux, decodes directly from `/proc/self/fd/<fd>` of the verified open
/// regular-file inode so a concurrent unlink+recreate or symlink swap cannot
/// race into a fabricated empty snapshot or follow a symlink.
pub fn read_regular_file_snapshot(path: &Path) -> Result<Option<Vec<CultCacheEnvelope>>> {
    let Some(file) = open_verified_regular_file(path)? else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd_path = format!("/proc/self/fd/{}", file.as_raw_fd());
        // Verify /proc/self/fd/<fd> exists so an unmounted /proc fails as an
        // io::Error (ProjectionUnreadable) instead of letting cultcache-rs treat
        // ENOENT as an absent empty store.
        std::fs::symlink_metadata(&fd_path).map_err(|error| {
            anyhow::Error::new(error)
                .context(format!("inspecting {fd_path} for {}", path.display()))
        })?;
        let path_str = path.display().to_string();
        let entries = SingleFileMessagePackBackingStore::new(&fd_path)
            .pull_all_read_only_snapshot()
            .map_err(|error| {
                if let Some(unreadable) = error
                    .downcast_ref::<cultcache_rs::CultCacheStoreUnreadable>()
                    .or_else(|| {
                        error
                            .chain()
                            .find_map(|cause| cause.downcast_ref::<cultcache_rs::CultCacheStoreUnreadable>())
                    })
                {
                    let mut rewritten = unreadable.clone();
                    rewritten.path = path.to_path_buf();
                    let detail = error
                        .source()
                        .map(|s| format!("{s:#}").replace(&fd_path, &path_str))
                        .unwrap_or_else(|| format!("{error:#}").replace(&fd_path, &path_str));
                    anyhow::anyhow!(detail).context(rewritten)
                } else if let Some(io_err) = error
                    .chain()
                    .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                {
                    let normalized = format!("{error:#}").replace(&fd_path, &path_str);
                    anyhow::Error::new(std::io::Error::new(io_err.kind(), normalized))
                } else {
                    anyhow::anyhow!(format!("{error:#}").replace(&fd_path, &path_str))
                }
            })?;
        drop(file);
        Ok(Some(entries))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let entries = SingleFileMessagePackBackingStore::new(path).pull_all_read_only_snapshot()?;
        if entries.is_empty() && !regular_file_exists(path)? {
            drop(file);
            return Ok(None);
        }
        drop(file);
        Ok(Some(entries))
    }
}

fn file_absent_unreadable_error() -> anyhow::Error {
    anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
        .context("Idunn projection file is absent; preserving existing correlations")
        .context(ProjectionUnreadable)
}

impl CultCacheIdunnProjectionSource {
    fn entries(&self) -> Result<Option<Vec<CultCacheEnvelope>>> {
        read_regular_file_snapshot(&self.path).map_err(|error| {
            // The store's decode step reports its failures as text, so an
            // I/O error in the chain here is from opening or reading the
            // file and from nothing the file said.
            if error.chain().any(|cause| cause.is::<std::io::Error>()) {
                error.context(ProjectionUnreadable)
            } else {
                error
            }
        })
    }
}

/// The projection file could not be opened or read. Marks the read step only:
/// a failure while decoding or validating what was read never carries it,
/// whatever it wraps.
#[derive(Debug)]
pub struct ProjectionUnreadable;

impl std::fmt::Display for ProjectionUnreadable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Idunn's projection file could not be read")
    }
}

impl std::error::Error for ProjectionUnreadable {}

fn provider_anchor(
    entries: &[CultCacheEnvelope],
    target: &str,
) -> Result<Option<GameCultServiceTrustAnchorRecord>> {
    unique_envelope(
        entries,
        GameCultServiceTrustAnchorRecord::TYPE,
        &runtime_presence_anchor_id(target),
    )?
    .map(|envelope| {
        ensure_schema(envelope, GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA)?;
        decode_canonical(&envelope.payload, "provider trust anchor")
    })
    .transpose()
}

fn assemble_projection(
    entries: &[CultCacheEnvelope],
    provider_anchor: Option<GameCultServiceTrustAnchorRecord>,
    expected_envelope: &CultCacheEnvelope,
    incarnation: &IncarnationRef,
) -> Result<IdunnRuntimeProjection> {
    ensure_schema(expected_envelope, IDUNN_EXPECTED_INCARNATION_SCHEMA)?;
    let expected = IdunnExpectedIncarnationRecord::decode_canonical(&expected_envelope.payload)?;
    ensure!(
        IncarnationRef::of(&expected)? == *incarnation,
        "Expected projection key is substituted"
    );
    let key = incarnation.key();
    let activation = unique_envelope(entries, IdunnRuntimeActivationRecord::TYPE, &key)?
        .map(|envelope| {
            ensure_schema(envelope, IDUNN_RUNTIME_ACTIVATION_SCHEMA)?;
            IdunnRuntimeActivationRecord::decode_canonical(&envelope.payload)
        })
        .transpose()?;
    let current_lease = unique_envelope(entries, IdunnProcessWriteLeaseRecord::TYPE, &key)?
        .map(|envelope| {
            ensure_schema(envelope, IDUNN_PROCESS_WRITE_LEASE_SCHEMA)?;
            IdunnProcessWriteLeaseRecord::decode_canonical(&envelope.payload)
        })
        .transpose()?;
    let projection = IdunnRuntimeProjection {
        expected,
        provider_anchor,
        activation,
        current_lease,
    };
    projection
        .validate()
        .context(PresenceAuthorityRefused("Idunn's projection is invalid"))?;
    Ok(projection)
}

pub trait OdinCorrelationSigner {
    fn identity_id(&self) -> &str;
    fn public_key(&self) -> &[u8];
    fn sign_correlation(&self, unsigned_payload: &[u8]) -> Result<Vec<u8>>;
}

impl OdinCorrelationSigner for ServiceIdentitySigner<OdinTopologyIdentity> {
    fn identity_id(&self) -> &str {
        &self.entry().identity_id
    }

    fn public_key(&self) -> &[u8] {
        &self.entry().public_key
    }

    fn sign_correlation(&self, unsigned_payload: &[u8]) -> Result<Vec<u8>> {
        Ok(self
            .sign::<OdinRuntimeTopologyCorrelationPurpose>(unsigned_payload)
            .signature)
    }
}

impl<T: OdinCorrelationSigner + ?Sized> OdinCorrelationSigner for &T {
    fn identity_id(&self) -> &str {
        (*self).identity_id()
    }

    fn public_key(&self) -> &[u8] {
        (*self).public_key()
    }

    fn sign_correlation(&self, unsigned_payload: &[u8]) -> Result<Vec<u8>> {
        (*self).sign_correlation(unsigned_payload)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedPresence {
    pub canonical_bytes: Vec<u8>,
    pub trusted_received_at_unix_millis: u64,
    pub stored_at: String,
}

impl AdmittedPresence {
    fn new(canonical_bytes: Vec<u8>, trusted_received_at_unix_millis: u64) -> Result<Self> {
        Ok(Self {
            canonical_bytes,
            trusted_received_at_unix_millis,
            stored_at: rfc3339_millis(trusted_received_at_unix_millis)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCorrelation {
    pub canonical_bytes: Vec<u8>,
    pub stored_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredAdmittedActivation {
    pub activation_sha256: String,
    pub activations: BTreeSet<String>,
    pub is_set_v2: bool,
    pub signer_identity_id: String,
    pub signature: Vec<u8>,
    pub stored_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OdinStoreQuery {
    pub incarnation: IncarnationRef,
    pub provider_signer_identity_id: String,
    pub dependencies: Vec<IncarnationRef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OdinStoreSnapshot {
    pub query: OdinStoreQuery,
    /// True only when the underlying topology store file itself was absent on
    /// disk (not merely when this target's records were selectively deleted
    /// from an intact store).
    pub store_absent: bool,
    pub presence: Option<AdmittedPresence>,
    pub admitted_activation: Option<StoredAdmittedActivation>,
    pub correlation: Option<StoredCorrelation>,
    pub dependency_correlations: BTreeMap<IncarnationRef, Option<StoredCorrelation>>,
}

pub trait OdinTopologyStore {
    fn read(&self, query: OdinStoreQuery) -> Result<OdinStoreSnapshot>;

    fn compare_exchange(
        &self,
        observed: &OdinStoreSnapshot,
        replacement_presence: Option<&AdmittedPresence>,
        replacement_admitted_activation: Option<&StoredAdmittedActivation>,
        replacement_correlation: &StoredCorrelation,
    ) -> Result<bool>;

    fn withdraw_correlation(&self, incarnation: &IncarnationRef) -> Result<()>;

    /// Claim the next correlation sequence for this target, never returning a
    /// value already used. `prior` is the sequence of the currently stored
    /// correlation, or 0 when there is none.
    ///
    /// The mark is advanced before the correlation that uses it is published,
    /// so a crash in between leaves it ahead. That is the safe direction:
    /// sequences may skip, they may never repeat.
    fn reserve_publisher_sequence(&self, target: &str, prior: u64) -> Result<u64>;

    /// Bind Odin's topology Ed25519 verifying key so persisted correlations are
    /// cryptographically authenticated before their `publisher_sequence` can
    /// advance watermarks or in-process sequence floors.
    fn bind_topology_verifier(&self, _identity_id: &str, _public_key: &[u8]) {}
}

/// Odin's durable replay and correlation store. It persists existing CultNet
/// documents directly instead of inventing a parallel admission schema.
pub struct CultCacheOdinTopologyStore {
    path: PathBuf,
    watermark_floor: std::sync::Mutex<BTreeMap<String, u64>>,
    topology_verifier: std::sync::Mutex<Option<(String, Vec<u8>)>>,
}

impl CultCacheOdinTopologyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let store = Self {
            path: path.into(),
            watermark_floor: std::sync::Mutex::new(BTreeMap::new()),
            topology_verifier: std::sync::Mutex::new(None),
        };
        if let Ok(Some(entries)) = read_regular_file_snapshot(&store.path) {
            store.observe_entries(&entries);
        }
        store
    }

    pub fn with_verifier(self, identity_id: impl Into<String>, public_key: &[u8]) -> Self {
        self.bind_topology_verifier(&identity_id.into(), public_key);
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn verify_correlation_bytes(&self, canonical_bytes: &[u8]) -> bool {
        let verifier = self
            .topology_verifier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some((expected_identity, public_key)) = verifier else {
            return true;
        };
        let Ok((signed, unsigned)) =
            OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(canonical_bytes)
        else {
            return false;
        };
        if signed.signer_identity_id != expected_identity {
            return false;
        }
        verify_service_identity_signature_with_public_key::<
            OdinTopologyIdentity,
            OdinRuntimeTopologyCorrelationPurpose,
        >(
            &public_key,
            &unsigned,
            &ServiceIdentitySignature {
                identity_id: signed.signer_identity_id,
                signature: signed.signature,
            },
        )
        .is_ok()
    }

    fn record_floor(&self, target: &str, sequence: u64) {
        if sequence == 0 {
            return;
        }
        let mut floors = self
            .watermark_floor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        floors
            .entry(target.to_string())
            .and_modify(|v| *v = (*v).max(sequence))
            .or_insert(sequence);
    }

    fn observe_entries(&self, entries: &[CultCacheEnvelope]) {
        // Count (type, key) multiplicity first; if ANY Odin watermark or
        // correlation identity is duplicated in this snapshot, treat the
        // snapshot as tampered/ambiguous and observe no floors from it.
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for entry in entries {
            if entry.r#type == TOPOLOGY_PUBLISHER_WATERMARK_TYPE
                || entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
            {
                let count = counts
                    .entry((entry.r#type.as_str(), entry.key.as_str()))
                    .or_insert(0);
                *count += 1;
                if *count > 1 {
                    return;
                }
            }
        }
        let mut floors = self
            .watermark_floor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in entries {
            if entry.r#type == TOPOLOGY_PUBLISHER_WATERMARK_TYPE {
                if let Ok(seq) = decode_publisher_watermark(&entry.key, entry)
                    && seq > 0
                {
                    floors
                        .entry(entry.key.clone())
                        .and_modify(|v| *v = (*v).max(seq))
                        .or_insert(seq);
                }
            } else if entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                && let Ok(stored) = decode_correlation_envelope(entry)
                && self.verify_correlation_bytes(&stored.canonical_bytes)
                && let Ok(corr) = decode_correlation(&stored.canonical_bytes)
                && corr.publisher_sequence > 0
            {
                floors
                    .entry(corr.target)
                    .and_modify(|v| *v = (*v).max(corr.publisher_sequence))
                    .or_insert(corr.publisher_sequence);
            }
        }
    }

    /// Remove every correlation not keyed by an incarnation. Those were written
    /// by the previous, target-keyed Odin; nothing reads them under this
    /// contract, and left in place `stored_snapshot` would serve them to the
    /// Verse as current. Presence records are kept whatever their key: the
    /// self publisher sequence is continued from them.
    pub fn retire_legacy_correlations(&self) -> Result<usize> {
        for _ in 0..CAS_ATTEMPTS {
            let Some(entries) = read_regular_file_snapshot(&self.path)? else {
                return Ok(0);
            };
            // Fail closed on any duplicate correlation (type, key) before
            // extracting legacy sequences or mutating watermarks on disk.
            let mut corr_counts: BTreeMap<&str, usize> = BTreeMap::new();
            for entry in &entries {
                if entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE {
                    let count = corr_counts.entry(entry.key.as_str()).or_insert(0);
                    *count += 1;
                    if *count > 1 {
                        bail!(
                            "CultCache identity ({}, {}) is ambiguous: {} envelopes",
                            entry.r#type,
                            entry.key,
                            *count
                        );
                    }
                }
            }
            let mut legacy_max: BTreeMap<String, u64> = BTreeMap::new();
            let mut retained = Vec::with_capacity(entries.len());
            let mut removed = 0usize;
            for entry in &entries {
                if entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                    && IncarnationRef::parse_key(&entry.key).is_none()
                {
                    if self.verify_correlation_bytes(&entry.payload)
                        && let Ok(corr) = decode_legacy_correlation_envelope(entry)
                    {
                        legacy_max
                            .entry(corr.target)
                            .and_modify(|v| *v = (*v).max(corr.publisher_sequence))
                            .or_insert(corr.publisher_sequence);
                    }
                    removed += 1;
                } else {
                    retained.push(entry.clone());
                }
            }
            if removed == 0 {
                return Ok(0);
            }
            // Atomically preserve retired legacy publisher sequences in each
            // target's watermark record (failing closed on corrupt/duplicate watermarks).
            let stored_at = Utc::now().to_rfc3339();
            let mut committed_floors = Vec::with_capacity(legacy_max.len());
            for (target, legacy_seq) in legacy_max {
                let kept = upsert_watermark_strict(&mut retained, &target, legacy_seq, &stored_at)?;
                committed_floors.push((target, kept));
            }
            if SingleFileMessagePackBackingStore::new(&self.path)
                .compare_exchange_snapshot(&entries, &retained)?
            {
                self.observe_entries(&retained);
                for (target, kept) in committed_floors {
                    self.record_floor(&target, kept);
                }
                return Ok(removed);
            }
        }
        bail!("Odin topology store changed repeatedly while retiring legacy correlations")
    }
}

impl OdinTopologyStore for CultCacheOdinTopologyStore {
    fn bind_topology_verifier(&self, identity_id: &str, public_key: &[u8]) {
        *self
            .topology_verifier
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((identity_id.to_string(), public_key.to_vec()));
        self.watermark_floor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Ok(Some(entries)) = read_regular_file_snapshot(&self.path) {
            self.observe_entries(&entries);
        }
    }

    fn read(&self, mut query: OdinStoreQuery) -> Result<OdinStoreSnapshot> {
        query.dependencies.sort();
        query.dependencies.dedup();
        let raw_snapshot = read_regular_file_snapshot(&self.path)?;
        let store_absent = raw_snapshot.is_none();
        let entries = raw_snapshot.unwrap_or_default();
        let presence_key =
            presence_store_key(&query.incarnation, &query.provider_signer_identity_id);
        let presence = unique_envelope(
            &entries,
            GameCultRuntimePresenceHealthRecord::TYPE,
            &presence_key,
        )?
        .map(decode_presence_envelope)
        .transpose()?;
        let admitted_activation = unique_envelope(
            &entries,
            TOPOLOGY_ADMITTED_ACTIVATION_TYPE,
            &presence_key,
        )?
        .map(|envelope| {
            decode_admitted_activation_envelope(
                envelope,
                &presence_key,
                &query.incarnation.expected_sha256,
            )
        })
        .transpose()?;
        let correlation = unique_envelope(
            &entries,
            OdinRuntimeTopologyCorrelationRecord::TYPE,
            &query.incarnation.key(),
        )?
        .map(decode_correlation_envelope)
        .transpose()?;
        let mut dependency_correlations = BTreeMap::new();
        for dependency in &query.dependencies {
            let current = unique_envelope(
                &entries,
                OdinRuntimeTopologyCorrelationRecord::TYPE,
                &dependency.key(),
            )?
            .map(decode_correlation_envelope)
            .transpose()?;
            dependency_correlations.insert(dependency.clone(), current);
        }
        self.observe_entries(&entries);
        Ok(OdinStoreSnapshot {
            query,
            store_absent,
            presence,
            admitted_activation,
            correlation,
            dependency_correlations,
        })
    }

    fn compare_exchange(
        &self,
        observed: &OdinStoreSnapshot,
        replacement_presence: Option<&AdmittedPresence>,
        replacement_admitted_activation: Option<&StoredAdmittedActivation>,
        replacement_correlation: &StoredCorrelation,
    ) -> Result<bool> {
        let presence_key = presence_store_key(
            &observed.query.incarnation,
            &observed.query.provider_signer_identity_id,
        );
        let correlation_key = observed.query.incarnation.key();
        let mut conditions = BTreeMap::new();
        insert_condition(
            &mut conditions,
            CultCacheExpectedEnvelope {
                key: presence_key.clone(),
                r#type: GameCultRuntimePresenceHealthRecord::TYPE.into(),
                current: observed
                    .presence
                    .as_ref()
                    .map(|presence| presence_envelope(&presence_key, presence)),
            },
        )?;
        insert_condition(
            &mut conditions,
            CultCacheExpectedEnvelope {
                key: presence_key.clone(),
                r#type: TOPOLOGY_ADMITTED_ACTIVATION_TYPE.into(),
                current: observed
                    .admitted_activation
                    .as_ref()
                    .map(|admitted| {
                        admitted_activation_envelope(
                            &presence_key,
                            &observed.query.incarnation.expected_sha256,
                            admitted,
                        )
                    })
                    .transpose()?,
            },
        )?;
        insert_condition(
            &mut conditions,
            CultCacheExpectedEnvelope {
                key: correlation_key.clone(),
                r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
                current: observed
                    .correlation
                    .as_ref()
                    .map(|correlation| correlation_envelope(&correlation_key, correlation)),
            },
        )?;
        for (dependency, correlation) in &observed.dependency_correlations {
            let key = dependency.key();
            insert_condition(
                &mut conditions,
                CultCacheExpectedEnvelope {
                    key: key.clone(),
                    r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
                    current: correlation
                        .as_ref()
                        .map(|correlation| correlation_envelope(&key, correlation)),
                },
            )?;
        }
        let mut replacements = vec![correlation_envelope(
            &correlation_key,
            replacement_correlation,
        )];
        if let Some(presence) = replacement_presence {
            replacements.push(presence_envelope(&presence_key, presence));
        }
        if let Some(admitted) = replacement_admitted_activation {
            replacements.push(admitted_activation_envelope(
                &presence_key,
                &observed.query.incarnation.expected_sha256,
                admitted,
            )?);
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let swapped = SingleFileMessagePackBackingStore::new(&self.path)
            .compare_exchange(&conditions.into_values().collect::<Vec<_>>(), &replacements)?;
        if swapped
            && let Ok(corr) = decode_correlation(&replacement_correlation.canonical_bytes)
        {
            self.record_floor(&corr.target, corr.publisher_sequence);
        }
        Ok(swapped)
    }

    fn withdraw_correlation(&self, incarnation: &IncarnationRef) -> Result<()> {
        let key = incarnation.key();
        for _ in 0..CAS_ATTEMPTS {
            let Some(entries) = read_regular_file_snapshot(&self.path)? else {
                return Ok(());
            };
            let current =
                unique_envelope(&entries, OdinRuntimeTopologyCorrelationRecord::TYPE, &key)?;
            let Some(current) = current else {
                return Ok(());
            };
            // Verify envelope schema, canonical signed payload, key/target
            // binding, and stored_at receipt time before mutating any watermark
            // or in-process watermark floor.
            let stored = decode_correlation_envelope(current)?;
            let withdrawn = decode_correlation(&stored.canonical_bytes)?;
            let verified_seq = if self.verify_correlation_bytes(&stored.canonical_bytes) {
                withdrawn.publisher_sequence
            } else {
                0
            };
            let mut replacement = entries
                .iter()
                .filter(|entry| *entry != current)
                .cloned()
                .collect::<Vec<_>>();
            let kept = upsert_watermark_strict(
                &mut replacement,
                &withdrawn.target,
                verified_seq,
                &Utc::now().to_rfc3339(),
            )?;
            if SingleFileMessagePackBackingStore::new(&self.path)
                .compare_exchange_snapshot(&entries, &replacement)?
            {
                self.observe_entries(&replacement);
                self.record_floor(&withdrawn.target, kept);
                return Ok(());
            }
        }
        bail!("Odin topology store changed repeatedly while withdrawing correlation")
    }

    fn reserve_publisher_sequence(&self, target: &str, prior: u64) -> Result<u64> {
        for _ in 0..CAS_ATTEMPTS {
            let entries = read_regular_file_snapshot(&self.path)?.unwrap_or_default();
            // Fail closed on any duplicate Odin watermark or correlation
            // (type, key) before reading sibling_max or mutating watermarks.
            let mut id_counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
            for entry in &entries {
                if entry.r#type == TOPOLOGY_PUBLISHER_WATERMARK_TYPE
                    || entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                {
                    let count = id_counts
                        .entry((entry.r#type.as_str(), entry.key.as_str()))
                        .or_insert(0);
                    *count += 1;
                    if *count > 1 {
                        bail!(
                            "CultCache identity ({}, {}) is ambiguous: {} envelopes",
                            entry.r#type,
                            entry.key,
                            *count
                        );
                    }
                }
            }
            let current = unique_envelope(&entries, TOPOLOGY_PUBLISHER_WATERMARK_TYPE, target)?;
            let stored = current
                .map(|envelope| decode_publisher_watermark(target, envelope))
                .transpose()?
                .unwrap_or(0);
            // Also observe any existing correlation sequence for this target (including
            // sibling incarnations on pre-watermark migration) and our in-process floor
            // so a transient missing topology.cc never resets a live process back to 1.
            let mut corr_key_counts: BTreeMap<&str, usize> = BTreeMap::new();
            for entry in &entries {
                if entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE {
                    *corr_key_counts.entry(entry.key.as_str()).or_insert(0) += 1;
                }
            }
            let sibling_max = entries
                .iter()
                .filter(|entry| {
                    entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                        && corr_key_counts.get(entry.key.as_str()).copied().unwrap_or(0) == 1
                })
                .filter_map(|entry| decode_correlation_envelope(entry).ok())
                .filter(|stored| self.verify_correlation_bytes(&stored.canonical_bytes))
                .filter_map(|stored| decode_correlation(&stored.canonical_bytes).ok())
                .filter(|corr| corr.target == target)
                .map(|corr| corr.publisher_sequence)
                .max()
                .unwrap_or(0);
            let floor = self
                .watermark_floor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(target)
                .copied()
                .unwrap_or(0);
            let next = stored
                .max(prior)
                .max(sibling_max)
                .max(floor)
                .checked_add(1)
                .context("Odin topology publisher sequence exhausted")?;
            let replacement = publisher_watermark_envelope(target, next, &Utc::now().to_rfc3339())?;
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            if SingleFileMessagePackBackingStore::new(&self.path).compare_exchange(
                &[CultCacheExpectedEnvelope {
                    key: target.into(),
                    r#type: TOPOLOGY_PUBLISHER_WATERMARK_TYPE.into(),
                    current: current.cloned(),
                }],
                &[replacement],
            )? {
                self.observe_entries(&entries);
                let mut floors = self
                    .watermark_floor
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                floors
                    .entry(target.to_string())
                    .and_modify(|v| *v = (*v).max(next))
                    .or_insert(next);
                return Ok(next);
            }
        }
        bail!("Odin topology store changed repeatedly while reserving a publisher sequence")
    }
}

fn upsert_watermark_strict(
    entries: &mut Vec<CultCacheEnvelope>,
    target: &str,
    min_seq: u64,
    stored_at: &str,
) -> Result<u64> {
    if min_seq == 0 {
        return Ok(0);
    }
    let existing = unique_envelope(entries, TOPOLOGY_PUBLISHER_WATERMARK_TYPE, target)?;
    let existing_seq = match existing {
        Some(envelope) => decode_publisher_watermark(target, envelope)?,
        None => 0,
    };
    let next_seq = min_seq.max(existing_seq);
    if min_seq > existing_seq {
        let wm = publisher_watermark_envelope(target, next_seq, stored_at)?;
        if let Some(pos) = entries
            .iter()
            .position(|e| e.r#type == TOPOLOGY_PUBLISHER_WATERMARK_TYPE && e.key == target)
        {
            entries[pos] = wm;
        } else {
            entries.push(wm);
        }
    }
    Ok(next_seq)
}

fn publisher_watermark_envelope(
    target: &str,
    sequence: u64,
    stored_at: &str,
) -> Result<CultCacheEnvelope> {
    Ok(CultCacheEnvelope {
        key: target.into(),
        r#type: TOPOLOGY_PUBLISHER_WATERMARK_TYPE.into(),
        payload: rmp_serde::to_vec(&(TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA, target, sequence))?,
        stored_at: stored_at.to_owned(),
        schema_id: Some(TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA.into()),
    })
}

fn decode_publisher_watermark(target: &str, envelope: &CultCacheEnvelope) -> Result<u64> {
    ensure_schema(envelope, TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA)?;
    let (schema, stored_target, sequence): (String, String, u64) =
        decode_canonical(&envelope.payload, "Odin topology publisher watermark")?;
    ensure!(
        schema == TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA && stored_target == target,
        "Odin topology publisher watermark names another target or schema"
    );
    parse_rfc3339_millis(&envelope.stored_at)?;
    Ok(sequence)
}

fn is_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256-").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn admitted_activation_unsigned_payload(
    presence_key: &str,
    expected_projection_sha256: &str,
    activation_sha256: &str,
    signer_identity_id: &str,
) -> Result<Vec<u8>> {
    let mut unsigned = TOPOLOGY_ADMITTED_ACTIVATION_DOMAIN.to_vec();
    unsigned.extend_from_slice(&rmp_serde::to_vec(&(
        TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA,
        presence_key,
        expected_projection_sha256,
        activation_sha256,
        signer_identity_id,
    ))?);
    Ok(unsigned)
}

fn admitted_activation_set_unsigned_payload(
    presence_key: &str,
    expected_projection_sha256: &str,
    activations: &[String],
    signer_identity_id: &str,
) -> Result<Vec<u8>> {
    let mut unsigned = TOPOLOGY_ADMITTED_ACTIVATION_SET_DOMAIN.to_vec();
    unsigned.extend_from_slice(&rmp_serde::to_vec(&(
        TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA,
        presence_key,
        expected_projection_sha256,
        activations,
        signer_identity_id,
    ))?);
    Ok(unsigned)
}

fn admitted_activation_envelope(
    presence_key: &str,
    expected_projection_sha256: &str,
    admitted: &StoredAdmittedActivation,
) -> Result<CultCacheEnvelope> {
    if admitted.is_set_v2 {
        let sorted: Vec<&str> = admitted.activations.iter().map(String::as_str).collect();
        Ok(CultCacheEnvelope {
            key: presence_key.into(),
            r#type: TOPOLOGY_ADMITTED_ACTIVATION_TYPE.into(),
            payload: rmp_serde::to_vec(&(
                TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA,
                presence_key,
                expected_projection_sha256,
                &sorted,
                admitted.signer_identity_id.as_str(),
                &admitted.signature,
            ))?,
            stored_at: admitted.stored_at.clone(),
            schema_id: Some(TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA.into()),
        })
    } else {
        Ok(CultCacheEnvelope {
            key: presence_key.into(),
            r#type: TOPOLOGY_ADMITTED_ACTIVATION_TYPE.into(),
            payload: rmp_serde::to_vec(&(
                TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA,
                presence_key,
                expected_projection_sha256,
                admitted.activation_sha256.as_str(),
                admitted.signer_identity_id.as_str(),
                &admitted.signature,
            ))?,
            stored_at: admitted.stored_at.clone(),
            schema_id: Some(TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA.into()),
        })
    }
}

fn decode_admitted_activation_envelope(
    envelope: &CultCacheEnvelope,
    presence_key: &str,
    expected_projection_sha256: &str,
) -> Result<StoredAdmittedActivation> {
    match envelope.schema_id.as_deref() {
        Some(TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA) => {
            let (schema, stored_key, stored_expected, activation_sha256, signer_identity_id, signature): (
                String,
                String,
                String,
                String,
                String,
                Vec<u8>,
            ) = decode_canonical(&envelope.payload, "Odin topology admitted activation")?;
            ensure!(
                schema == TOPOLOGY_ADMITTED_ACTIVATION_SCHEMA
                    && stored_key == presence_key
                    && stored_expected == expected_projection_sha256
                    && is_sha256_digest(&activation_sha256)
                    && !signer_identity_id.is_empty()
                    && signature.len() == 64,
                "Odin topology admitted activation names another incarnation, invalid digest, or schema"
            );
            parse_rfc3339_millis(&envelope.stored_at)?;
            let mut activations = BTreeSet::new();
            activations.insert(activation_sha256.clone());
            Ok(StoredAdmittedActivation {
                activation_sha256,
                activations,
                is_set_v2: false,
                signer_identity_id,
                signature,
                stored_at: envelope.stored_at.clone(),
            })
        }
        Some(TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA) => {
            let (schema, stored_key, stored_expected, activations_vec, signer_identity_id, signature): (
                String,
                String,
                String,
                Vec<String>,
                String,
                Vec<u8>,
            ) = decode_canonical(&envelope.payload, "Odin topology admitted activation set")?;
            ensure!(
                schema == TOPOLOGY_ADMITTED_ACTIVATION_SET_SCHEMA
                    && stored_key == presence_key
                    && stored_expected == expected_projection_sha256
                    && !activations_vec.is_empty()
                    && activations_vec.iter().all(|d| is_sha256_digest(d))
                    && activations_vec.windows(2).all(|w| w[0] < w[1])
                    && !signer_identity_id.is_empty()
                    && signature.len() == 64,
                "Odin topology admitted activation set names another incarnation, invalid digest, or schema"
            );
            parse_rfc3339_millis(&envelope.stored_at)?;
            let activation_sha256 = activations_vec[0].clone();
            let activations: BTreeSet<String> = activations_vec.into_iter().collect();
            Ok(StoredAdmittedActivation {
                activation_sha256,
                activations,
                is_set_v2: true,
                signer_identity_id,
                signature,
                stored_at: envelope.stored_at.clone(),
            })
        }
        other => bail!(
            "Odin topology admitted activation has unexpected schema {:?}",
            other
        ),
    }
}

/// Odin's own runtime presence cannot be admitted under the authority Idunn
/// projects: the authority cannot be established, or the claim, or the stored
/// presence of the same activation, does not authenticate under it. Marks the
/// failure for the serving loop; see `survive` in the daemon.
#[derive(Debug)]
pub struct PresenceAuthorityRefused(pub &'static str);

impl std::fmt::Display for PresenceAuthorityRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for PresenceAuthorityRefused {}

pub struct OdinTopologyAuthority<P, S, K, C> {
    projections: P,
    store: S,
    signer: K,
    clock: C,
    idunn_anchor: ServiceIdentityTrustAnchor,
    policy: AuthenticationPolicy,
    admitted_activations: std::sync::Mutex<BTreeMap<String, BTreeSet<String>>>,
}

impl<P, S, K, C> OdinTopologyAuthority<P, S, K, C>
where
    P: IdunnProjectionSource,
    S: OdinTopologyStore,
    K: OdinCorrelationSigner,
    C: Clock,
{
    pub fn new(
        projections: P,
        store: S,
        signer: K,
        clock: C,
        idunn_anchor: ServiceIdentityTrustAnchor,
        policy: AuthenticationPolicy,
    ) -> Self {
        store.bind_topology_verifier(signer.identity_id(), signer.public_key());
        Self {
            projections,
            store,
            signer,
            clock,
            idunn_anchor,
            policy,
            admitted_activations: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Cryptographically authenticate a stored presence envelope against the
    /// live Idunn projection and `idunn_anchor` before serving it as
    /// `odin-observed` in the public RUDP catalog.
    pub fn verify_public_presence(
        &self,
        envelope: &CultCacheEnvelope,
        projection: &IdunnRuntimeProjection,
        now: u64,
    ) -> Result<Option<(GameCultRuntimePresenceHealthRecord, bool)>> {
        if envelope.schema_id.as_deref() != Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA) {
            return Ok(None);
        }
        let presence = decode_presence(&envelope.payload)?;
        let stored_at = match parse_rfc3339_millis(&envelope.stored_at) {
            Ok(ts) => ts,
            Err(_) => return Ok(None),
        };
        if stored_at > now.saturating_add(self.policy.presence_maximum_future_skew_millis) {
            return Ok(None);
        }
        let expected_key = presence_store_key(
            &IncarnationRef::new(
                presence.target.clone(),
                presence.expected_projection_sha256.clone(),
            ),
            &presence.signer_identity_id,
        );
        if envelope.key != expected_key {
            return Ok(None);
        }
        if projection.validate().is_err() {
            return Ok(None);
        }
        let (Some(authority), authority_disagreements) =
            classify_runtime_authority(projection, &self.idunn_anchor, now)?
        else {
            return Ok(None);
        };
        if !authority_disagreements.is_empty() {
            return Ok(None);
        }
        let (lease_sha256, lease_disagreement) = classify_current_lease(projection)?;
        if lease_disagreement.is_some() {
            return Ok(None);
        }
        if authenticate_runtime_presence_claim(
            &envelope.payload,
            &authority,
            self.presence_context(stored_at),
        )
        .is_err()
        {
            return Ok(None);
        }
        let Ok(claim) = authenticate_runtime_presence_claim(
            &envelope.payload,
            &authority,
            self.presence_context(now),
        ) else {
            return Ok(None);
        };
        let Ok(correlated) = correlate_runtime_presence_claim(claim, &authority) else {
            return Ok(None);
        };
        if !correlated.disagreements().is_empty() {
            return Ok(None);
        }
        let mut lease_disagreements = Vec::new();
        let verified_lease = correlate_write_lease(
            &projection.expected,
            lease_sha256.as_deref(),
            presence.write_lease_sha256.as_deref(),
            &presence.state,
            &mut lease_disagreements,
        );
        if !lease_disagreements.is_empty() {
            return Ok(None);
        }
        let lease_bound = verified_lease.is_some() && verified_lease == lease_sha256;
        Ok(Some((presence, lease_bound)))
    }

    fn record_admitted_activation(&self, presence_key: &str, activation_sha256: &str) {
        let mut map = self
            .admitted_activations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.entry(presence_key.to_string())
            .or_default()
            .insert(activation_sha256.to_string());
    }

    fn has_in_process_admitted_activation(
        &self,
        presence_key: &str,
        activation_sha256: &str,
    ) -> bool {
        self.admitted_activations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(presence_key)
            .is_some_and(|set| set.contains(activation_sha256))
    }

    fn in_process_admitted_activations(&self, presence_key: &str) -> BTreeSet<String> {
        self.admitted_activations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(presence_key)
            .cloned()
            .unwrap_or_default()
    }

    fn sign_admitted_activation_set(
        &self,
        presence_key: &str,
        expected_projection_sha256: &str,
        activations: &BTreeSet<String>,
        stored_at: &str,
    ) -> Result<StoredAdmittedActivation> {
        ensure!(
            !activations.is_empty(),
            "cannot sign empty admitted activation set"
        );
        let signer_identity_id = self.signer.identity_id().to_string();
        if activations.len() == 1 {
            let only = activations.iter().next().unwrap().clone();
            let unsigned = admitted_activation_unsigned_payload(
                presence_key,
                expected_projection_sha256,
                &only,
                &signer_identity_id,
            )?;
            let signature = self.signer.sign_correlation(&unsigned)?;
            Ok(StoredAdmittedActivation {
                activation_sha256: only,
                activations: activations.clone(),
                is_set_v2: false,
                signer_identity_id,
                signature,
                stored_at: stored_at.to_string(),
            })
        } else {
            let sorted: Vec<String> = activations.iter().cloned().collect();
            let unsigned = admitted_activation_set_unsigned_payload(
                presence_key,
                expected_projection_sha256,
                &sorted,
                &signer_identity_id,
            )?;
            let signature = self.signer.sign_correlation(&unsigned)?;
            Ok(StoredAdmittedActivation {
                activation_sha256: sorted[0].clone(),
                activations: activations.clone(),
                is_set_v2: true,
                signer_identity_id,
                signature,
                stored_at: stored_at.to_string(),
            })
        }
    }

    fn verify_admitted_activation(
        &self,
        presence_key: &str,
        expected_projection_sha256: &str,
        admitted: &StoredAdmittedActivation,
    ) -> Result<()> {
        ensure!(
            admitted.signer_identity_id == self.signer.identity_id(),
            "Odin topology admitted activation signer identity does not match"
        );
        let unsigned = if admitted.is_set_v2 {
            ensure!(
                admitted.activations.len() >= 2
                    && admitted.activations.iter().next().map(String::as_str)
                        == Some(admitted.activation_sha256.as_str()),
                "Odin topology admitted activation v2 set is inconsistent"
            );
            let sorted: Vec<String> = admitted.activations.iter().cloned().collect();
            admitted_activation_set_unsigned_payload(
                presence_key,
                expected_projection_sha256,
                &sorted,
                &admitted.signer_identity_id,
            )?
        } else {
            ensure!(
                admitted.activations.len() == 1
                    && admitted.activations.contains(&admitted.activation_sha256),
                "Odin topology admitted activation v1 record is inconsistent"
            );
            admitted_activation_unsigned_payload(
                presence_key,
                expected_projection_sha256,
                &admitted.activation_sha256,
                &admitted.signer_identity_id,
            )?
        };
        verify_service_identity_signature_with_public_key::<
            OdinTopologyIdentity,
            OdinRuntimeTopologyCorrelationPurpose,
        >(
            self.signer.public_key(),
            &unsigned,
            &ServiceIdentitySignature {
                identity_id: admitted.signer_identity_id.clone(),
                signature: admitted.signature.clone(),
            },
        )
        .context("Odin topology admitted activation signature is invalid")?;
        Ok(())
    }

    fn verify_stored_correlation_signature(&self, stored: &StoredCorrelation) -> bool {
        let Ok((signed, unsigned)) =
            OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(
                &stored.canonical_bytes,
            )
        else {
            return false;
        };
        if signed.signer_identity_id != self.signer.identity_id() {
            return false;
        }
        verify_service_identity_signature_with_public_key::<
            OdinTopologyIdentity,
            OdinRuntimeTopologyCorrelationPurpose,
        >(
            self.signer.public_key(),
            &unsigned,
            &ServiceIdentitySignature {
                identity_id: signed.signer_identity_id,
                signature: signed.signature,
            },
        )
        .is_ok()
    }

    fn signed_correlation_admitted_activation(
        &self,
        observed: &OdinStoreSnapshot,
        expected_projection_sha256: &str,
    ) -> Option<String> {
        observed.correlation.as_ref().and_then(|value| {
            let (signed, unsigned) =
                OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(
                    &value.canonical_bytes,
                )
                .ok()?;
            verify_service_identity_signature_with_public_key::<
                OdinTopologyIdentity,
                OdinRuntimeTopologyCorrelationPurpose,
            >(
                self.signer.public_key(),
                &unsigned,
                &ServiceIdentitySignature {
                    identity_id: signed.signer_identity_id,
                    signature: signed.signature,
                },
            )
            .ok()?;
            if signed.expected_projection_sha256 != expected_projection_sha256
                || !(signed.present || signed.observed_presence_publisher_sequence.is_some())
            {
                return None;
            }
            let act = signed.current_activation_sha256?;
            is_sha256_digest(&act).then_some(act)
        })
    }

    fn correlation_proves_current_activation(
        &self,
        observed: &OdinStoreSnapshot,
        authority: &cultnet_rs::VerifiedRuntimeAuthority,
    ) -> bool {
        self.signed_correlation_admitted_activation(observed, authority.expected_sha256())
            .as_deref()
            == Some(authority.activation_sha256())
    }

    /// Correlate one incarnation's Expected with any previously admitted raw
    /// observation. With no admitted observation this can only produce
    /// Expected, never Present. An incarnation Idunn no longer projects has its
    /// correlation withdrawn; its presence history stays.
    pub fn refresh(&self, incarnation: &IncarnationRef) -> Result<Option<Vec<u8>>> {
        match self.projections.lookup_projection_state(incarnation)? {
            ProjectionLookup::Present(projection) => self.reconcile(*projection, None).map(Some),
            ProjectionLookup::IncarnationAbsent => {
                self.store.withdraw_correlation(incarnation)?;
                Ok(None)
            }
            ProjectionLookup::FileAbsent => Err(file_absent_unreadable_error()),
        }
    }

    /// Authenticate and monotonically admit one exact provider-owned presence.
    ///
    /// The presence names the Expected it was issued under, and that selects
    /// the incarnation it is evidence about. A presence for an incarnation
    /// Idunn does not project is refused; it is never matched against another
    /// incarnation of the same target.
    pub fn admit_presence(
        &self,
        target: &str,
        canonical_presence: &[u8],
        trusted_received_at_unix_millis: u64,
    ) -> Result<Vec<u8>> {
        let claimed = decode_presence(canonical_presence)?;
        ensure!(
            claimed.target == target,
            "runtime presence names another target than its document key"
        );
        let incarnation = IncarnationRef::new(target, claimed.expected_projection_sha256.clone());
        let projection = match self.projections.lookup_projection_state(&incarnation)? {
            ProjectionLookup::Present(projection) => *projection,
            ProjectionLookup::IncarnationAbsent => {
                bail!("runtime presence has no current Expected projection for its incarnation")
            }
            ProjectionLookup::FileAbsent => return Err(file_absent_unreadable_error()),
        };
        self.reconcile(
            projection,
            Some((canonical_presence, trusted_received_at_unix_millis)),
        )
    }

    /// Return the exact signed bytes admitted by Odin for transport.
    pub fn current_signed_correlation(
        &self,
        incarnation: &IncarnationRef,
    ) -> Result<Option<Vec<u8>>> {
        self.refresh(incarnation)
    }

    fn reconcile(
        &self,
        projection: IdunnRuntimeProjection,
        incoming: Option<(&[u8], u64)>,
    ) -> Result<Vec<u8>> {
        projection.validate()?;
        let now = self.clock.now_unix_millis()?;
        let (authority, projection_disagreements) =
            classify_runtime_authority(&projection, &self.idunn_anchor, now)
                .context(PresenceAuthorityRefused(
                    "the projected runtime authority cannot be verified",
                ))?;
        // A host whose clock has not reached the anchor's binding (booting
        // before time sync) cannot yet tell whether the anchor is good. That is
        // not a refusal of the authority, so it must not end Odin: it retries.
        if authority.is_none()
            && incoming.is_some()
            && only_clock_precedes_anchor(&projection, &projection_disagreements, now)
        {
            bail!("the clock ({now}) precedes the provider trust anchor's binding; retrying");
        }
        let expected_projection_sha256 = projection.expected.canonical_sha256()?;
        let (lease_sha256, lease_disagreement) = classify_current_lease(&projection)?;
        let query = OdinStoreQuery {
            incarnation: IncarnationRef::new(
                projection.expected.target.clone(),
                expected_projection_sha256.clone(),
            ),
            provider_signer_identity_id: projection.expected.expected_signer_identity_id.clone(),
            dependencies: managed_dependency_incarnations(&projection.expected.dependencies),
        };

        let presence_key =
            presence_store_key(&query.incarnation, &query.provider_signer_identity_id);
        for _ in 0..CAS_ATTEMPTS {
            let observed = self.store.read(query.clone())?;
            let admitted = self.select_presence(&observed, incoming, authority.as_ref(), now)?;
            let correlation_proves_current = authority
                .as_ref()
                .is_some_and(|auth| self.correlation_proves_current_activation(&observed, auth));
            let proves_current_activation_for_backfill = matches!(
                admitted,
                SelectedPresence::Current { .. } | SelectedPresence::Expired(_)
            ) || correlation_proves_current;
            let dependencies = self.dependency_evidence(
                &projection.expected.dependencies,
                &expected_projection_sha256,
                &observed,
                now,
            )?;
            let (presence, mut disagreements, replacement_presence) = match admitted {
                SelectedPresence::None => (None, projection_disagreements.clone(), None),
                SelectedPresence::Stale(stored) => {
                    let record = decode_presence(&stored.canonical_bytes)?;
                    let mut disagreements = projection_disagreements.clone();
                    disagreements.push(OdinTopologyDisagreement {
                        code: "stored-presence-not-current".into(),
                        expected: projection
                            .activation
                            .as_ref()
                            .map(IdunnRuntimeActivationRecord::canonical_sha256)
                            .transpose()?,
                        observed: Some(record.activation_witness_sha256),
                    });
                    (None, disagreements, None)
                }
                SelectedPresence::Expired(stored) => {
                    let record = decode_presence(&stored.canonical_bytes)?;
                    let mut disagreements = projection_disagreements.clone();
                    disagreements.push(OdinTopologyDisagreement {
                        code: "stored-presence-expired".into(),
                        expected: Some(format!(
                            "max-age-ms:{}",
                            self.policy.presence_maximum_age_millis
                        )),
                        observed: Some(format!("observed-at:{}", record.observed_at_unix_millis)),
                    });
                    (None, disagreements, None)
                }
                SelectedPresence::Current {
                    correlation,
                    replacement,
                } => {
                    let mut disagreements = projection_disagreements.clone();
                    disagreements.extend_from_slice(correlation.disagreements());
                    (Some(correlation), disagreements, replacement)
                }
            };
            if let Some(disagreement) = &lease_disagreement {
                disagreements.push(disagreement.clone());
            }
            if presence.is_none() {
                disagreements.push(OdinTopologyDisagreement {
                    code: "signed-presence-missing".into(),
                    expected: Some("dual-authenticated-runtime-presence".into()),
                    observed: None,
                });
                disagreements.extend(projection.expected.capabilities.iter().enumerate().map(
                    |(index, capability)| OdinTopologyDisagreement {
                        code: format!("expected-capability-{index:03}-missing"),
                        expected: Some(format!(
                            "{}/{}/{} capacity>={}",
                            capability.capability,
                            capability.schema,
                            capability.compatibility,
                            capability.minimum_capacity
                        )),
                        observed: None,
                    },
                ));
            }

            let observed_write_lease = if let Some(presence) = &presence {
                correlate_write_lease(
                    &projection.expected,
                    lease_sha256.as_deref(),
                    presence.claim().record().write_lease_sha256.as_deref(),
                    &presence.claim().record().state,
                    &mut disagreements,
                )
            } else {
                None
            };
            disagreements.sort_by(|left, right| left.code.cmp(&right.code));

            let prior = observed
                .correlation
                .as_ref()
                .map(|stored| decode_correlation(&stored.canonical_bytes))
                .transpose()?;
            let presence_record = presence.as_ref().map(|value| value.claim().record());
            let ready = presence_record.is_some_and(|record| record.state == "active")
                && disagreements.is_empty()
                && dependencies
                    .iter()
                    .all(|dependency| dependency_permits_ready(&dependency.kind, dependency.ready));
            let mut correlation = OdinRuntimeTopologyCorrelationRecord {
                schema_version: ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA.into(),
                target: projection.expected.target.clone(),
                expected_projection_sha256: projection.expected.canonical_sha256()?,
                expected: true,
                current_activation_sha256: projection
                    .activation
                    .as_ref()
                    .map(IdunnRuntimeActivationRecord::canonical_sha256)
                    .transpose()?,
                signed_presence_sha256: presence
                    .as_ref()
                    .map(|value| value.claim().signed_presence_sha256().into()),
                observed_presence_state: presence_record.map(|record| record.state.clone()),
                observed_presence_publisher_sequence: presence_record
                    .map(|record| record.publisher_sequence),
                observed_write_lease_sha256: observed_write_lease,
                observed_capabilities: presence_record
                    .map_or_else(Vec::new, |record| record.capabilities.clone()),
                runtime_id: projection.expected.runtime_id.clone(),
                runtime_instance_id: projection
                    .activation
                    .as_ref()
                    .map(|activation| activation.runtime_instance_id.clone()),
                present: presence.is_some(),
                ready,
                dependencies,
                disagreements,
                signer_identity_id: self.signer.identity_id().into(),
                // Placeholder. A sequence is only reserved once the facts are
                // known to have changed, below; same_correlation_facts compares
                // against the prior's sequence regardless of what sits here.
                publisher_sequence: prior.as_ref().map_or(0, |record| record.publisher_sequence),
                observed_at_unix_millis: now,
                signature_algorithm: "ed25519".into(),
                signature: Vec::new(),
            };
            let stored_at = rfc3339_millis(now)?;
            // Build the monotone append-only union of all verified admitted
            // activations (existing verified disk set, live in-process set,
            // Odin-signed present=true correlation on disk, and current
            // authority when proving/admitting). Neither an older replayed
            // correlation nor an older replayed admitted_activation record can
            // ever subtract an activation during authority == Some or None.
            let mut target_activations = self.in_process_admitted_activations(&presence_key);
            let verified_disk_activations = observed.admitted_activation.as_ref().and_then(|a| {
                self.verify_admitted_activation(&presence_key, &expected_projection_sha256, a)
                    .ok()
                    .map(|()| &a.activations)
            });
            if let Some(disk_set) = verified_disk_activations {
                target_activations.extend(disk_set.iter().cloned());
            }
            if let Some(corr_act) =
                self.signed_correlation_admitted_activation(&observed, &expected_projection_sha256)
            {
                target_activations.insert(corr_act);
            }
            if let Some(auth) = authority.as_ref()
                && (replacement_presence.is_some() || proves_current_activation_for_backfill)
            {
                target_activations.insert(auth.activation_sha256().to_string());
            }
            let replacement_admitted_activation = if !target_activations.is_empty() {
                let already_recorded =
                    verified_disk_activations.is_some_and(|disk_set| *disk_set == target_activations);
                if already_recorded {
                    None
                } else {
                    Some(self.sign_admitted_activation_set(
                        &presence_key,
                        &expected_projection_sha256,
                        &target_activations,
                        &stored_at,
                    )?)
                }
            } else {
                None
            };
            let prior_verified = observed
                .correlation
                .as_ref()
                .is_some_and(|stored| self.verify_stored_correlation_signature(stored));
            let verified_prior_seq = if prior_verified {
                prior.as_ref().map_or(0, |record| record.publisher_sequence)
            } else {
                0
            };
            let refresh_due = prior.as_ref().is_some_and(|record| {
                record.observed_at_unix_millis > now
                    || now.saturating_sub(record.observed_at_unix_millis)
                        >= self.policy.correlation_maximum_age_millis / 2
            });
            if replacement_presence.is_none()
                && replacement_admitted_activation.is_none()
                && !refresh_due
                && prior_verified
                && let Some(prior) = &prior
                && same_correlation_facts(prior, &correlation)
            {
                return Ok(observed
                    .correlation
                    .context("decoded prior correlation disappeared")?
                    .canonical_bytes);
            }
            // Validate correlation shape and Expected bindings BEFORE reserving
            // a publisher sequence so a contract rejection can never burn a
            // watermark or fsync the store in a refresh loop.
            {
                let mut preview = correlation.clone();
                preview.publisher_sequence = verified_prior_seq.saturating_add(1).max(1);
                preview.unsigned_signature_payload()?;
                preview.signature = vec![0; 64];
                preview.validate_against_expected(&projection.expected, lease_sha256.as_deref())?;
            }
            // Reserved only after the dedupe and shape validation: a refresh
            // that observes nothing new or would fail validation must not burn
            // a sequence or fsync the store. Reserved from a mark that survives
            // withdrawal, not derived from an unverified stored correlation, so
            // a withdrawn correlation does not take the count with it and a
            // forged correlation cannot exhaust the sequence space. See
            // TOPOLOGY_PUBLISHER_WATERMARK_SCHEMA.
            correlation.publisher_sequence = self
                .store
                .reserve_publisher_sequence(&observed.query.incarnation.target, verified_prior_seq)?;
            correlation.signature = self
                .signer
                .sign_correlation(&correlation.unsigned_signature_payload()?)?;
            let canonical = correlation.canonical_bytes()?;
            correlation.validate_against_expected(&projection.expected, lease_sha256.as_deref())?;
            let (signed, unsigned) =
                OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(&canonical)?;
            verify_service_identity_signature_with_public_key::<
                OdinTopologyIdentity,
                OdinRuntimeTopologyCorrelationPurpose,
            >(
                self.signer.public_key(),
                &unsigned,
                &ServiceIdentitySignature {
                    identity_id: signed.signer_identity_id,
                    signature: signed.signature,
                },
            )?;
            if let Some(authority) = &authority {
                authenticate_odin_runtime_topology_correlation(
                    &canonical,
                    authority,
                    lease_sha256.as_deref(),
                    self.signer.public_key(),
                    OdinTopologyAuthenticationContext {
                        trusted_received_at_unix_millis: now,
                        maximum_age_millis: self.policy.correlation_maximum_age_millis,
                        maximum_future_skew_millis: self
                            .policy
                            .correlation_maximum_future_skew_millis,
                    },
                )?;
            }
            let stored_correlation = StoredCorrelation {
                canonical_bytes: canonical.clone(),
                stored_at,
            };
            if self.store.compare_exchange(
                &observed,
                replacement_presence.as_ref(),
                replacement_admitted_activation.as_ref(),
                &stored_correlation,
            )? {
                if let Some(admitted_act) = &replacement_admitted_activation {
                    for act in &admitted_act.activations {
                        self.record_admitted_activation(&presence_key, act);
                    }
                }
                return Ok(canonical);
            }
        }
        bail!("Odin topology store changed repeatedly during correlation")
    }

    fn select_presence(
        &self,
        observed: &OdinStoreSnapshot,
        incoming: Option<(&[u8], u64)>,
        authority: Option<&cultnet_rs::VerifiedRuntimeAuthority>,
        now: u64,
    ) -> Result<SelectedPresence> {
        let presence_key = presence_store_key(
            &observed.query.incarnation,
            &observed.query.provider_signer_identity_id,
        );
        // Clear in-process activation provenance ONLY when the topology store
        // file itself was genuinely absent on disk (preserving recovery after
        // `remove_file(topology.cc)` + `refresh()` + `admit_presence()`, while
        // keeping selective deletion / old-correlation replay blocked).
        if observed.store_absent {
            self.admitted_activations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        if let Some(admitted) = observed.admitted_activation.as_ref() {
            self.verify_admitted_activation(
                &presence_key,
                &observed.query.incarnation.expected_sha256,
                admitted,
            )?;
            for act in &admitted.activations {
                self.record_admitted_activation(&presence_key, act);
            }
        }
        if let Some(corr_act) = self.signed_correlation_admitted_activation(
            observed,
            &observed.query.incarnation.expected_sha256,
        ) {
            self.record_admitted_activation(&presence_key, &corr_act);
        }
        let Some(authority) = authority else {
            if incoming.is_some() {
                return Err(PresenceAuthorityRefused(
                    "runtime presence has no exact current activation and provider anchor",
                )
                .into());
            }
            return Ok(observed
                .presence
                .as_ref()
                .map_or(SelectedPresence::None, |stored| {
                    SelectedPresence::Stale(stored.clone())
                }));
        };
        let correlation_proves_current_activation =
            self.correlation_proves_current_activation(observed, authority);
        if correlation_proves_current_activation {
            self.record_admitted_activation(&presence_key, authority.activation_sha256());
        }
        let disk_admitted_activation_proves_current = observed
            .admitted_activation
            .as_ref()
            .is_some_and(|admitted| admitted.activations.contains(authority.activation_sha256()));
        let admitted_activation_proves_current = disk_admitted_activation_proves_current
            || self.has_in_process_admitted_activation(&presence_key, authority.activation_sha256());
        let selected = if let Some((bytes, received_at)) = incoming {
            if let Some(stored_presence) = observed
                .presence
                .as_ref()
                .filter(|stored| stored.canonical_bytes == bytes)
            {
                let stored_claim = authenticate_runtime_presence_claim(
                    &stored_presence.canonical_bytes,
                    authority,
                    self.presence_context(stored_presence.trusted_received_at_unix_millis),
                )
                .context(PresenceAuthorityRefused(
                    "stored presence of the current activation no longer authenticates",
                ))?;
                authenticate_runtime_presence_claim(
                    &stored_presence.canonical_bytes,
                    authority,
                    self.presence_context(now),
                )
                .context("replayed runtime presence has expired")?;
                return Ok(SelectedPresence::Current {
                    correlation: Box::new(correlate_runtime_presence_claim(
                        stored_claim,
                        authority,
                    )?),
                    replacement: None,
                });
            }
            ensure!(
                received_at <= now.saturating_add(self.policy.presence_maximum_future_skew_millis),
                "runtime presence trusted_received_at_unix_millis is in the future relative to Odin clock"
            );
            let claim = authenticate_runtime_presence_claim(
                bytes,
                authority,
                self.presence_context(received_at),
            )
            .context(PresenceAuthorityRefused(
                "runtime presence does not authenticate under the projected authority",
            ))?;
            authenticate_runtime_presence_claim(bytes, authority, self.presence_context(now))
                .context("runtime presence is stale or future-dated relative to Odin clock")?;
            let same_publisher = match observed.presence.as_ref() {
                Some(stored) => {
                    let claims_current_activation = admitted_activation_proves_current
                        || correlation_proves_current_activation
                        || decode_presence(&stored.canonical_bytes).is_ok_and(|record| {
                            record.activation_witness_sha256 == authority.activation_sha256()
                                || record.activation_signer_identity_id
                                    == authority.activation().activation_signer_identity_id
                        });
                    // Cryptographically authenticate under the current activation
                    // signer first so disagreement-bearing claims (mismatched
                    // self-asserted activation_witness_sha256, valid current-activation
                    // signature) STILL enforce monotonic sequence progression and cannot
                    // be rolled back by replaying an earlier sequence.
                    match authenticate_runtime_presence_claim(
                        &stored.canonical_bytes,
                        authority,
                        self.presence_context(stored.trusted_received_at_unix_millis),
                    ) {
                        Ok(authenticated) => Some(authenticated),
                        Err(error) if claims_current_activation => {
                            return Err(error).context(PresenceAuthorityRefused(
                                "stored presence of the current activation no longer authenticates",
                            ));
                        }
                        Err(_) => None,
                    }
                }
                None => {
                    if admitted_activation_proves_current || correlation_proves_current_activation {
                        return Err(PresenceAuthorityRefused(
                            "stored presence of the current activation is missing",
                        )
                        .into());
                    }
                    None
                }
            };
            if let Some(stored) = &same_publisher {
                let stored_sequence = stored.record().publisher_sequence;
                if claim.record().publisher_sequence < stored_sequence {
                    bail!("runtime presence publisher sequence was reordered");
                }
                if claim.record().publisher_sequence == stored_sequence {
                    bail!("runtime presence publisher sequence was reused with different bytes");
                }
            }
            let replacement = AdmittedPresence::new(bytes.to_vec(), received_at)?;
            Some((claim, Some(replacement)))
        } else if let Some(stored) = &observed.presence {
            match authenticate_runtime_presence_claim(
                &stored.canonical_bytes,
                authority,
                self.presence_context(stored.trusted_received_at_unix_millis),
            ) {
                Ok(_) => match authenticate_runtime_presence_claim(
                    &stored.canonical_bytes,
                    authority,
                    self.presence_context(now),
                ) {
                    Ok(claim) => Some((claim, None)),
                    Err(_) => return Ok(SelectedPresence::Expired(stored.clone())),
                },
                Err(error) => {
                    // A stored presence that no longer authenticates is a
                    // disagreement about that one incarnation, never a reason
                    // for the rendezvous to stop. On 2026-09-11 a provider's
                    // continuity restart left its previous presence in this
                    // store; treating that as tampering took Odin down, and
                    // every restart read the same record and died again.
                    let prior_matches_current =
                        observed.correlation.as_ref().is_some_and(|value| {
                            decode_correlation(&value.canonical_bytes).is_ok_and(|record| {
                                record.present
                                    && record.expected_projection_sha256
                                        == authority.expected_sha256()
                                    && record.current_activation_sha256.as_deref()
                                        == Some(authority.activation_sha256())
                            })
                        });
                    if prior_matches_current {
                        eprintln!(
                            "Odin holds a presence for Expected {} that no longer authenticates under the authority its correlation named; recorded as stale: {error:#}",
                            authority.expected_sha256()
                        );
                    }
                    return Ok(SelectedPresence::Stale(stored.clone()));
                }
            }
        } else {
            None
        };
        match selected {
            Some((claim, replacement)) => Ok(SelectedPresence::Current {
                correlation: Box::new(correlate_runtime_presence_claim(claim, authority)?),
                replacement,
            }),
            None => Ok(SelectedPresence::None),
        }
    }

    fn dependency_evidence(
        &self,
        requirements: &[IdunnExpectedDependency],
        expected_projection_sha256: &str,
        observed: &OdinStoreSnapshot,
        now: u64,
    ) -> Result<Vec<OdinRuntimeDependencyEvidence>> {
        requirements
            .iter()
            .map(|requirement| {
                let mut evidence = OdinRuntimeDependencyEvidence {
                    kind: requirement.kind.clone(),
                    capability: requirement.capability.clone(),
                    schema: requirement.schema.clone(),
                    compatibility: requirement.compatibility.clone(),
                    provider_id: requirement.provider_id.clone(),
                    provider_authority: requirement.provider_authority.clone(),
                    provider_expected_projection_sha256: requirement
                        .provider_expected_projection_sha256
                        .clone(),
                    provider_endpoint: requirement.provider_endpoint.clone(),
                    observed_capacity: None,
                    provider_evidence_sha256: None,
                    ready: false,
                };
                if requirement.kind == "external-operator-binding" {
                    // An external-operator-binding provider is admitted by the
                    // operator directly in Idunn's Expected projection rather
                    // than observed as a managed incarnation. When the binding
                    // names a provider and endpoint, the Expected projection's
                    // own digest is the authority evidence attesting it so the
                    // correlation satisfies CultNet's Ready dependency contract.
                    if requirement.provider_authority.as_deref()
                        == Some("external-operator-binding")
                        && requirement.provider_id.is_some()
                        && requirement.provider_expected_projection_sha256.is_none()
                        && requirement.provider_endpoint.is_some()
                    {
                        evidence.observed_capacity = Some(requirement.minimum_capacity);
                        evidence.provider_evidence_sha256 =
                            Some(expected_projection_sha256.to_owned());
                        evidence.ready = true;
                    }
                    return Ok(evidence);
                }
                let Some(provider_id) = requirement.provider_id.as_deref() else {
                    return Ok(evidence);
                };
                if requirement.provider_authority.as_deref() != Some("managed-incarnation") {
                    return Ok(evidence);
                }
                let Some(provider_expected_sha256) =
                    requirement.provider_expected_projection_sha256.as_deref()
                else {
                    return Ok(evidence);
                };
                let provider_incarnation =
                    IncarnationRef::new(provider_id, provider_expected_sha256);
                let provider_projection = match self
                    .projections
                    .lookup_projection_state(&provider_incarnation)
                {
                    Ok(ProjectionLookup::Present(projection)) => *projection,
                    Ok(ProjectionLookup::IncarnationAbsent) => return Ok(evidence),
                    Ok(ProjectionLookup::FileAbsent) => {
                        return Err(file_absent_unreadable_error());
                    }
                    Err(error)
                        if error.is::<ProjectionUnreadable>()
                            || error
                                .chain()
                                .any(|cause| cause.is::<ProjectionUnreadable>()) =>
                    {
                        return Err(error);
                    }
                    Err(_) => return Ok(evidence),
                };
                if provider_projection.validate().is_err() {
                    return Ok(evidence);
                }
                if let Some(endpoint) = requirement.provider_endpoint.as_deref()
                    && provider_projection
                        .expected
                        .route
                        .as_ref()
                        .map(|route| route.stable_endpoint.as_str())
                        != Some(endpoint)
                {
                    return Ok(evidence);
                }
                let Ok((Some(provider_authority), authority_disagreements)) =
                    classify_runtime_authority(&provider_projection, &self.idunn_anchor, now)
                else {
                    return Ok(evidence);
                };
                if !authority_disagreements.is_empty() {
                    return Ok(evidence);
                }
                let Some(stored) = observed
                    .dependency_correlations
                    .get(&provider_incarnation)
                    .and_then(Option::as_ref)
                else {
                    return Ok(evidence);
                };
                let Ok((current_lease_sha256, lease_disagreement)) =
                    classify_current_lease(&provider_projection)
                else {
                    return Ok(evidence);
                };
                if lease_disagreement.is_some() {
                    return Ok(evidence);
                }
                let Ok(authenticated) = authenticate_odin_runtime_topology_correlation(
                    &stored.canonical_bytes,
                    &provider_authority,
                    current_lease_sha256.as_deref(),
                    self.signer.public_key(),
                    OdinTopologyAuthenticationContext {
                        trusted_received_at_unix_millis: now,
                        maximum_age_millis: self.policy.correlation_maximum_age_millis,
                        maximum_future_skew_millis: self
                            .policy
                            .correlation_maximum_future_skew_millis,
                    },
                ) else {
                    return Ok(evidence);
                };
                let provider = authenticated.record();
                let capacity = provider
                    .observed_capabilities
                    .iter()
                    .find(|capability| {
                        capability.capability == requirement.capability
                            && capability.schema == requirement.schema
                            && capability.compatibility == requirement.compatibility
                    })
                    .map(|capability| capability.capacity);
                evidence.observed_capacity = capacity;
                evidence.provider_evidence_sha256 = Some(provider.canonical_sha256()?);
                evidence.ready = provider.ready
                    && capacity.is_some_and(|capacity| capacity >= requirement.minimum_capacity);
                Ok(evidence)
            })
            .collect()
    }

    fn presence_context(
        &self,
        trusted_received_at_unix_millis: u64,
    ) -> RuntimePresenceAuthenticationContext {
        RuntimePresenceAuthenticationContext {
            trusted_received_at_unix_millis,
            maximum_age_millis: self.policy.presence_maximum_age_millis,
            maximum_future_skew_millis: self.policy.presence_maximum_future_skew_millis,
        }
    }
}

enum SelectedPresence {
    None,
    Stale(AdmittedPresence),
    Expired(AdmittedPresence),
    Current {
        correlation: Box<cultnet_rs::RuntimePresenceCorrelation>,
        replacement: Option<AdmittedPresence>,
    },
}

fn correlate_write_lease(
    expected: &IdunnExpectedIncarnationRecord,
    current: Option<&str>,
    observed: Option<&str>,
    presence_state: &str,
    disagreements: &mut Vec<OdinTopologyDisagreement>,
) -> Option<String> {
    if presence_state == "warming" && observed.is_none() {
        return None;
    }
    if expected.write_lease_required && current.is_some() && current == observed {
        return observed.map(str::to_string);
    }
    if expected.write_lease_required {
        disagreements.push(OdinTopologyDisagreement {
            code: "write-lease".into(),
            expected: Some(
                current
                    .unwrap_or("current-idunn-process-write-lease")
                    .into(),
            ),
            observed: observed.map(str::to_string),
        });
    } else if observed.is_some() {
        disagreements.push(OdinTopologyDisagreement {
            code: "unexpected-write-lease".into(),
            expected: None,
            observed: observed.map(str::to_string),
        });
    }
    None
}

fn same_correlation_facts(
    prior: &OdinRuntimeTopologyCorrelationRecord,
    next: &OdinRuntimeTopologyCorrelationRecord,
) -> bool {
    let mut normalized = next.clone();
    normalized.publisher_sequence = prior.publisher_sequence;
    normalized.observed_at_unix_millis = prior.observed_at_unix_millis;
    normalized.signature = prior.signature.clone();
    &normalized == prior
}

fn managed_dependency_incarnations(
    requirements: &[IdunnExpectedDependency],
) -> Vec<IncarnationRef> {
    requirements
        .iter()
        .filter(|dependency| {
            dependency.provider_authority.as_deref() == Some("managed-incarnation")
        })
        .filter_map(|dependency| {
            Some(IncarnationRef::new(
                dependency.provider_id.clone()?,
                dependency.provider_expected_projection_sha256.clone()?,
            ))
        })
        .collect()
}

/// Whether one dependency lets its dependent be Ready. Matches CultNet's
/// `OdinRuntimeTopologyCorrelationRecord::validate_shape` invariant: only an
/// optional dependency may be `ready: false` on a Ready correlation. Bound
/// `external-operator-binding` dependencies are marked `ready: true` with
/// Expected-projection evidence in `dependency_evidence`.
fn dependency_permits_ready(kind: &str, ready: bool) -> bool {
    kind == "optional" || ready
}

const PROVIDER_ANCHOR_TIME_CODE: &str = "provider-trust-anchor-time";

fn classify_runtime_authority(
    projection: &IdunnRuntimeProjection,
    idunn_anchor: &ServiceIdentityTrustAnchor,
    now: u64,
) -> Result<(
    Option<cultnet_rs::VerifiedRuntimeAuthority>,
    Vec<OdinTopologyDisagreement>,
)> {
    let expected = &projection.expected;
    let expected_sha256 = expected.canonical_sha256()?;
    let mut disagreements = Vec::new();
    match &projection.provider_anchor {
        None => disagreements.push(OdinTopologyDisagreement {
            code: "provider-trust-anchor-missing".into(),
            expected: Some(expected.expected_signer_identity_id.clone()),
            observed: None,
        }),
        Some(anchor) => {
            push_disagreement(
                &mut disagreements,
                "provider-trust-anchor-id",
                Some(runtime_presence_anchor_id(&expected.target)),
                Some(anchor.trust_anchor_id.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "provider-service-id",
                Some(expected.target.clone()),
                Some(anchor.service_id.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "provider-runtime-id",
                Some(expected.runtime_id.clone()),
                Some(anchor.runtime_id.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "provider-signer-identity",
                Some(expected.expected_signer_identity_id.clone()),
                Some(anchor.signer_identity_id.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "provider-signing-purpose",
                Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SIGNING_PURPOSE.into()),
                Some(anchor.signing_purpose.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "provider-signed-schema",
                Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
                Some(anchor.signed_schema.clone()),
            );
            if anchor.bound_at_unix_millis > now
                || anchor
                    .expires_at_unix_millis
                    .is_some_and(|expires_at| now >= expires_at)
            {
                disagreements.push(OdinTopologyDisagreement {
                    code: PROVIDER_ANCHOR_TIME_CODE.into(),
                    expected: Some(format!("current-at:{now}")),
                    observed: Some(format!(
                        "bound:{};expires:{}",
                        anchor.bound_at_unix_millis,
                        anchor
                            .expires_at_unix_millis
                            .map_or_else(|| "none".into(), |value| value.to_string())
                    )),
                });
            }
        }
    }
    match &projection.activation {
        None => disagreements.push(OdinTopologyDisagreement {
            code: "current-activation-missing".into(),
            expected: Some(expected_sha256.clone()),
            observed: None,
        }),
        Some(activation) => {
            if activation.idunn_signer_identity_id != idunn_anchor.identity_id {
                disagreements.push(OdinTopologyDisagreement {
                    code: "activation-idunn-signer".into(),
                    expected: Some(idunn_anchor.identity_id.clone()),
                    observed: Some(activation.idunn_signer_identity_id.clone()),
                });
            } else {
                verify_service_identity_signature::<
                    IdunnServiceIdentity,
                    IdunnRuntimeActivationPurpose,
                >(
                    idunn_anchor,
                    &activation.unsigned_signature_payload()?,
                    &ServiceIdentitySignature {
                        identity_id: activation.idunn_signer_identity_id.clone(),
                        signature: activation.signature.clone(),
                    },
                )
                .context("verifying projected Idunn runtime activation")?;
            }
            push_disagreement(
                &mut disagreements,
                "activation-expected-projection",
                Some(expected_sha256.clone()),
                Some(activation.expected_projection_sha256.clone()),
            );
            push_disagreement(
                &mut disagreements,
                "activation-runtime-id",
                Some(expected.runtime_id.clone()),
                Some(activation.runtime_id.clone()),
            );
        }
    }
    disagreements.sort_by(|left, right| left.code.cmp(&right.code));
    let authority = if disagreements.is_empty() {
        let anchor = projection.provider_anchor.as_ref().unwrap();
        let activation = projection.activation.as_ref().unwrap();
        Some(verify_runtime_authority(
            expected,
            activation,
            idunn_anchor,
            &anchor.signer_public_key,
        )?)
    } else {
        None
    };
    Ok((authority, disagreements))
}

/// The projected provider anchor is not yet bound at `now` and nothing else
/// disagrees, so a later reading of the same projection would verify.
fn only_clock_precedes_anchor(
    projection: &IdunnRuntimeProjection,
    disagreements: &[OdinTopologyDisagreement],
    now: u64,
) -> bool {
    projection.provider_anchor.as_ref().is_some_and(|anchor| {
        anchor.bound_at_unix_millis > now
            && !anchor
                .expires_at_unix_millis
                .is_some_and(|expires_at| now >= expires_at)
    }) && disagreements
        .iter()
        .all(|disagreement| disagreement.code == PROVIDER_ANCHOR_TIME_CODE)
}

fn classify_current_lease(
    projection: &IdunnRuntimeProjection,
) -> Result<(Option<String>, Option<OdinTopologyDisagreement>)> {
    let Some(lease) = &projection.current_lease else {
        return Ok((None, None));
    };
    let lease_sha256 = lease.canonical_sha256()?;
    let activation = projection.activation.as_ref();
    let binds = activation
        .map(|activation| lease_binds(&projection.expected, activation, lease))
        .transpose()?
        .unwrap_or(false);
    if projection.expected.write_lease_required && binds {
        return Ok((Some(lease_sha256), None));
    }
    let expected_activation = activation
        .map(IdunnRuntimeActivationRecord::canonical_sha256)
        .transpose()?
        .unwrap_or_else(|| "none".into());
    Ok((
        None,
        Some(OdinTopologyDisagreement {
            code: "projected-write-lease".into(),
            expected: Some(format!(
                "expected:{};activation:{expected_activation}",
                projection.expected.canonical_sha256()?
            )),
            observed: Some(lease_sha256),
        }),
    ))
}

fn lease_binds(
    expected: &IdunnExpectedIncarnationRecord,
    activation: &IdunnRuntimeActivationRecord,
    lease: &IdunnProcessWriteLeaseRecord,
) -> Result<bool> {
    Ok(lease.target == expected.target
        && lease.expected_projection_sha256 == expected.canonical_sha256()?
        && lease.plan_id == expected.plan_id
        && lease.incarnation_id == expected.incarnation_id
        && lease.sealed_release_id == expected.sealed_release_id
        && lease.activation_witness_sha256 == activation.canonical_sha256()?
        && Some(lease.state_schema_generation.as_str())
            == expected.state_schema_generation.as_deref()
        && Some(lease.state_contract_sha256.as_str()) == expected.state_contract_sha256.as_deref()
        && lease.runtime_id == expected.runtime_id
        && lease.runtime_instance_id == activation.runtime_instance_id)
}

fn push_disagreement(
    disagreements: &mut Vec<OdinTopologyDisagreement>,
    code: &str,
    expected: Option<String>,
    observed: Option<String>,
) {
    if expected != observed {
        disagreements.push(OdinTopologyDisagreement {
            code: code.into(),
            expected,
            observed,
        });
    }
}

fn runtime_presence_anchor_id(target: &str) -> String {
    format!("root/{target}/runtime-presence")
}

fn presence_store_key(incarnation: &IncarnationRef, signer_identity_id: &str) -> String {
    format!("{}/{signer_identity_id}", incarnation.key())
}

fn unique_envelope<'a>(
    entries: &'a [CultCacheEnvelope],
    record_type: &str,
    key: &str,
) -> Result<Option<&'a CultCacheEnvelope>> {
    let mut matches = entries
        .iter()
        .filter(|entry| entry.r#type == record_type && entry.key == key);
    let current = matches.next();
    ensure!(matches.next().is_none(), "CultCache identity is ambiguous");
    Ok(current)
}

fn ensure_schema(envelope: &CultCacheEnvelope, schema: &str) -> Result<()> {
    ensure!(
        envelope.schema_id.as_deref() == Some(schema),
        "CultCache envelope schema is substituted"
    );
    Ok(())
}

const RUNTIME_PRESENCE_FIELD_COUNT: usize = 24;

fn messagepack_array_len(payload: &[u8]) -> Option<usize> {
    match *payload.first()? {
        marker @ 0x90..=0x9f => Some(usize::from(marker & 0x0f)),
        0xdc => Some(usize::from(u16::from_be_bytes([
            *payload.get(1)?,
            *payload.get(2)?,
        ]))),
        0xdd => usize::try_from(u32::from_be_bytes([
            *payload.get(1)?,
            *payload.get(2)?,
            *payload.get(3)?,
            *payload.get(4)?,
        ]))
        .ok(),
        _ => None,
    }
}

fn decode_canonical<T>(bytes: &[u8], label: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let value = cultcache_rs::decode_payload(bytes).with_context(|| format!("decoding {label}"))?;
    ensure!(
        rmp_serde::to_vec(&value)? == bytes,
        "{label} is not canonical positional MessagePack"
    );
    Ok(value)
}

/// Decode and validate a canonical 24-field runtime presence payload with
/// bounded MessagePack arity and nesting depth guards before deserialization.
pub fn decode_presence(bytes: &[u8]) -> Result<GameCultRuntimePresenceHealthRecord> {
    ensure!(
        messagepack_array_len(bytes) == Some(RUNTIME_PRESENCE_FIELD_COUNT),
        "runtime presence payload is not the 24-field positional contract"
    );
    let record: GameCultRuntimePresenceHealthRecord = decode_canonical(bytes, "runtime presence")?;
    record.validate()?;
    Ok(record)
}

fn decode_correlation(bytes: &[u8]) -> Result<OdinRuntimeTopologyCorrelationRecord> {
    Ok(OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(bytes)?.0)
}

fn decode_presence_envelope(envelope: &CultCacheEnvelope) -> Result<AdmittedPresence> {
    ensure_schema(envelope, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA)?;
    decode_presence(&envelope.payload)?;
    Ok(AdmittedPresence {
        canonical_bytes: envelope.payload.clone(),
        trusted_received_at_unix_millis: parse_rfc3339_millis(&envelope.stored_at)?,
        stored_at: envelope.stored_at.clone(),
    })
}

fn decode_correlation_envelope(envelope: &CultCacheEnvelope) -> Result<StoredCorrelation> {
    ensure_schema(envelope, ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA)?;
    let record = decode_correlation(&envelope.payload)?;
    ensure!(
        incarnation_key(&record.target, &record.expected_projection_sha256) == envelope.key,
        "stored correlation incarnation is substituted"
    );
    ensure!(
        parse_rfc3339_millis(&envelope.stored_at)? == record.observed_at_unix_millis,
        "stored correlation receipt time is substituted"
    );
    Ok(StoredCorrelation {
        canonical_bytes: envelope.payload.clone(),
        stored_at: envelope.stored_at.clone(),
    })
}

fn decode_legacy_correlation_envelope(
    envelope: &CultCacheEnvelope,
) -> Result<OdinRuntimeTopologyCorrelationRecord> {
    ensure_schema(envelope, ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA)?;
    let record = decode_correlation(&envelope.payload)?;
    ensure!(
        envelope.key == record.target,
        "legacy correlation target key is substituted"
    );
    ensure!(
        parse_rfc3339_millis(&envelope.stored_at)? == record.observed_at_unix_millis,
        "legacy correlation receipt time is substituted"
    );
    Ok(record)
}

fn presence_envelope(key: &str, presence: &AdmittedPresence) -> CultCacheEnvelope {
    CultCacheEnvelope {
        key: key.into(),
        r#type: GameCultRuntimePresenceHealthRecord::TYPE.into(),
        payload: presence.canonical_bytes.clone(),
        stored_at: presence.stored_at.clone(),
        schema_id: Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
    }
}

fn correlation_envelope(target: &str, correlation: &StoredCorrelation) -> CultCacheEnvelope {
    CultCacheEnvelope {
        key: target.into(),
        r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
        payload: correlation.canonical_bytes.clone(),
        stored_at: correlation.stored_at.clone(),
        schema_id: Some(ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA.into()),
    }
}

fn insert_condition(
    conditions: &mut BTreeMap<(String, String), CultCacheExpectedEnvelope>,
    condition: CultCacheExpectedEnvelope,
) -> Result<()> {
    let identity = (condition.r#type.clone(), condition.key.clone());
    if let Some(current) = conditions.get(&identity) {
        ensure!(
            current.current == condition.current,
            "store read set is incoherent"
        );
    } else {
        conditions.insert(identity, condition);
    }
    Ok(())
}

fn rfc3339_millis(value: u64) -> Result<String> {
    let value: i64 = value
        .try_into()
        .context("timestamp exceeds RFC3339 range")?;
    Ok(DateTime::<Utc>::from_timestamp_millis(value)
        .context("timestamp exceeds RFC3339 range")?
        .to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn parse_rfc3339_millis(value: &str) -> Result<u64> {
    DateTime::parse_from_rfc3339(value)?
        .timestamp_millis()
        .try_into()
        .context("CultCache timestamp predates Unix epoch")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cultnet_rs::{
        GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA, GameCultProviderHealthIdentity,
        GameCultRuntimeCapability, GameCultRuntimePresenceHealthPurpose, IdunnExpectedCapability,
        IdunnExpectedRoute, IdunnRuntimeActivationLaunch, IdunnRuntimeActivationSigner,
        IdunnServiceIdentity, enroll_service_identity_at,
    };
    use tempfile::TempDir;

    use super::*;

    const NOW: u64 = 1_000_000;

    /// Dev-only probe: decode a captured Idunn projection file and print what
    /// Odin's authority classifier sees for one target. Run against a snapshot
    /// taken from the host when Odin rejects its own presence:
    ///
    /// ```text
    /// ODIN_PROBE_PROJECTION=/path/topology.cc \
    /// ODIN_PROBE_IDUNN_ANCHOR=/path/idunn-anchor.cc \
    /// cargo test -p odin-daemon projection_authority_probe -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "reads host files named by ODIN_PROBE_* environment variables"]
    fn projection_authority_probe() -> Result<()> {
        let projection_path = std::env::var("ODIN_PROBE_PROJECTION")?;
        let anchor_path = std::env::var("ODIN_PROBE_IDUNN_ANCHOR")?;
        let target = std::env::var("ODIN_PROBE_TARGET").unwrap_or_else(|_| "odin".into());
        let entries =
            SingleFileMessagePackBackingStore::new(&anchor_path).pull_all_read_only_snapshot()?;
        let [envelope] = entries.as_slice() else {
            bail!("anchor store must contain exactly one document");
        };
        let idunn_anchor: ServiceIdentityTrustAnchor = rmp_serde::from_slice(&envelope.payload)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        let all = SingleFileMessagePackBackingStore::new(&projection_path)
            .pull_all_read_only_snapshot()?;
        println!("== envelopes in {projection_path}");
        for envelope in &all {
            println!(
                "  type={} key={} schema={:?} stored_at={}",
                envelope.r#type, envelope.key, envelope.schema_id, envelope.stored_at
            );
        }
        let projections =
            CultCacheIdunnProjectionSource::new(&projection_path).projections(&target)?;
        if projections.is_empty() {
            println!("== no incarnation-keyed projection for {target}");
            return Ok(());
        }
        for projection in projections {
            println!(
                "== projection for {target} incarnation {}",
                IncarnationRef::of(&projection.expected)?.key()
            );
            println!(
                "  expected sha        {}",
                projection.expected.canonical_sha256()?
            );
            println!(
                "  expected incarnation {}",
                projection.expected.incarnation_id
            );
            println!(
                "  activation          {:?} instance={:?} expected_sha={:?}",
                projection
                    .activation
                    .as_ref()
                    .map(|a| a.canonical_sha256())
                    .transpose()?,
                projection
                    .activation
                    .as_ref()
                    .map(|a| a.runtime_instance_id.clone()),
                projection
                    .activation
                    .as_ref()
                    .map(|a| a.expected_projection_sha256.clone()),
            );
            println!(
                "  lease               {:?}",
                projection
                    .current_lease
                    .as_ref()
                    .map(|l| l.canonical_sha256())
                    .transpose()?
            );
            println!(
                "  provider anchor     {:?} bound={:?} expires={:?}",
                projection
                    .provider_anchor
                    .as_ref()
                    .map(|a| a.trust_anchor_id.clone()),
                projection
                    .provider_anchor
                    .as_ref()
                    .map(|a| a.bound_at_unix_millis),
                projection
                    .provider_anchor
                    .as_ref()
                    .map(|a| a.expires_at_unix_millis),
            );
            let (authority, disagreements) =
                classify_runtime_authority(&projection, &idunn_anchor, now)?;
            println!("== authority present: {}", authority.is_some());
            for disagreement in &disagreements {
                println!(
                    "  DISAGREEMENT {} expected={:?} observed={:?}",
                    disagreement.code, disagreement.expected, disagreement.observed
                );
            }
            let (lease_sha256, lease_disagreement) = classify_current_lease(&projection)?;
            println!(
                "== lease binds: {:?} disagreement={:?}",
                lease_sha256,
                lease_disagreement.map(|d| d.code)
            );
        }
        Ok(())
    }

    /// The rebuild's negative check. A target being replaced has two live
    /// incarnations, and Idunn publishes the candidate's Expected beside the
    /// incumbent's. That publication must be unable to touch what the incumbent
    /// is: its presence stays admitted under its own incarnation, the
    /// candidate's presence is admitted under the candidate's, and neither
    /// correlation describes the other.
    #[test]
    fn a_candidate_expected_beside_the_incumbent_cannot_reject_its_presence() -> Result<()> {
        let world = TestWorld::new()?;
        let incumbent = world.service("odin", Vec::new(), true)?;
        let engine = world.engine(NOW);
        let incumbent_presence = incumbent.signed_presence(1, |_| {})?;
        let ready = decode_signed(&engine.admit_presence("odin", &incumbent_presence, NOW)?)?;
        assert!(ready.present && ready.ready);

        // Idunn seals a candidate: same target, new incarnation, no activation
        // or lease yet. This is exactly the write that used to kill the
        // incumbent.
        let mut candidate = incumbent.projection.clone();
        candidate.expected.plan_id = digest('9');
        candidate.expected.incarnation_id = "odin/generation-2".into();
        candidate.expected.validate()?;
        candidate.activation = None;
        candidate.current_lease = None;
        world.publish_projection(&candidate)?;
        let candidate_incarnation = IncarnationRef::of(&candidate.expected)?;
        assert_ne!(incumbent.incarnation()?, candidate_incarnation);
        assert_eq!(
            CultCacheIdunnProjectionSource::new(&world.projection_path)
                .projections("odin")?
                .len(),
            2
        );

        // The incumbent's next heartbeat is admitted exactly as before.
        let heartbeat = incumbent.signed_presence(2, |_| {})?;
        let still_ready =
            decode_signed(&engine.admit_presence("odin", &heartbeat, NOW + 5_000)?)?;
        assert!(still_ready.present && still_ready.ready);
        assert_eq!(
            still_ready.expected_projection_sha256,
            incumbent.incarnation()?.expected_sha256
        );

        // The candidate is Expected-only under its own key, and a refresh of
        // it does not disturb the incumbent's correlation.
        let candidate_only = decode_signed(&engine.refresh(&candidate_incarnation)?.unwrap())?;
        assert!(candidate_only.expected && !candidate_only.present);
        assert_eq!(
            candidate_only.expected_projection_sha256,
            candidate_incarnation.expected_sha256
        );
        let incumbent_again = decode_signed(
            &engine
                .current_signed_correlation(&incumbent.incarnation()?)?
                .unwrap(),
        )?;
        assert!(incumbent_again.present && incumbent_again.ready);
        Ok(())
    }

    /// A projection written by an Idunn that still keys records by target is
    /// not this contract, and must project nothing rather than something the
    /// reader half-understands.
    #[test]
    fn target_keyed_legacy_records_project_nothing() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let store = SingleFileMessagePackBackingStore::new(&world.projection_path);
        let current = store.pull_all_read_only_snapshot()?;
        let legacy: Vec<_> = current
            .iter()
            .map(|envelope| {
                let mut envelope = envelope.clone();
                if IncarnationRef::parse_key(&envelope.key).is_some() {
                    envelope.key = "ghostlight".into();
                }
                envelope
            })
            .collect();
        ensure!(store.compare_exchange_snapshot(&current, &legacy)?);
        let source = CultCacheIdunnProjectionSource::new(&world.projection_path);
        assert!(source.projections("ghostlight")?.is_empty());
        assert!(source.projection(&service.incarnation()?)?.is_none());
        Ok(())
    }

    /// An Expected that will not decode is its own incarnation's fault: another
    /// incarnation, even of the same target, is still read exactly.
    #[test]
    fn an_undecodable_expected_does_not_hide_its_sibling_incarnations() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let store = SingleFileMessagePackBackingStore::new(&world.projection_path);
        let current = store.pull_all_read_only_snapshot()?;
        let mut with_ghost = current.clone();
        with_ghost.push(CultCacheEnvelope {
            key: IncarnationRef::new("ghostlight", digest('a')).key(),
            r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
            payload: vec![0xc1, 0x00],
            stored_at: rfc3339_millis(NOW - 1_000)?,
            schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
        });
        ensure!(store.compare_exchange_snapshot(&current, &with_ghost)?);
        let source = CultCacheIdunnProjectionSource::new(&world.projection_path);
        assert!(source.projection(&service.incarnation()?)?.is_some());
        assert!(
            source
                .projection(&IncarnationRef::new("ghostlight", digest('a')))
                .is_err(),
            "the ghost itself is refused"
        );
        Ok(())
    }

    /// A store the target-keyed Odin wrote holds correlations under bare
    /// target keys. They are retired; presence history under any key stays.
    #[test]
    fn legacy_target_keyed_correlations_are_retired_and_presence_is_kept() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let presence = service.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);
        let correlation = engine.admit_presence("ghostlight", &presence, NOW)?;
        let store = SingleFileMessagePackBackingStore::new(&world.topology_path);
        let current = store.pull_all_read_only_snapshot()?;
        let mut with_legacy = current.clone();
        with_legacy.push(CultCacheEnvelope {
            key: "ghostlight".into(),
            r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
            payload: correlation,
            stored_at: rfc3339_millis(NOW - 1_000)?,
            schema_id: Some(ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA.into()),
        });
        with_legacy.push(CultCacheEnvelope {
            key: "ghostlight/legacy-signer".into(),
            r#type: GameCultRuntimePresenceHealthRecord::TYPE.into(),
            payload: presence.clone(),
            stored_at: rfc3339_millis(NOW - 1_000)?,
            schema_id: Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
        });
        ensure!(store.compare_exchange_snapshot(&current, &with_legacy)?);

        let odin_store = CultCacheOdinTopologyStore::new(&world.topology_path);
        assert_eq!(odin_store.retire_legacy_correlations()?, 1);
        assert_eq!(odin_store.retire_legacy_correlations()?, 0);
        let after = store.pull_all_read_only_snapshot()?;
        assert!(after.iter().all(|entry| {
            entry.r#type != OdinRuntimeTopologyCorrelationRecord::TYPE
                || IncarnationRef::parse_key(&entry.key).is_some()
        }));
        assert!(
            after
                .iter()
                .any(|entry| entry.key == "ghostlight/legacy-signer")
        );
        assert!(
            engine
                .current_signed_correlation(&service.incarnation()?)?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn withdrawing_a_correlation_does_not_reset_its_publisher_sequence() -> Result<()> {
        let temp = TempDir::new()?;
        let store = CultCacheOdinTopologyStore::new(temp.path().join("topology.cc"));

        assert_eq!(store.reserve_publisher_sequence("heimdall", 0)?, 1);
        assert_eq!(store.reserve_publisher_sequence("heimdall", 1)?, 2);

        // Idunn remembers the highest sequence it has admitted for a target and
        // refuses anything at or below it. If withdrawal took the count with
        // it, the next correlation would start at 1, be refused as a replay,
        // and be withdrawn again -- a deadlock that also lets a genuine replay
        // of the old sequence 2 outrank the fresh one.
        store.withdraw_correlation(&IncarnationRef::new("heimdall", digest('1')))?;
        assert_eq!(store.reserve_publisher_sequence("heimdall", 0)?, 3);

        // Each target counts on its own.
        assert_eq!(store.reserve_publisher_sequence("repixelizer", 0)?, 1);
        assert_eq!(store.reserve_publisher_sequence("heimdall", 0)?, 4);

        // A stored correlation ahead of the mark wins, which is what carries a
        // store written before the mark existed onto the new scheme.
        assert_eq!(store.reserve_publisher_sequence("heimdall", 99)?, 100);
        Ok(())
    }

    #[derive(Clone, Copy)]
    struct FixedClock(u64);

    impl Clock for FixedClock {
        fn now_unix_millis(&self) -> Result<u64> {
            Ok(self.0)
        }
    }

    struct TestService {
        projection: IdunnRuntimeProjection,
        provider_signer: ServiceIdentitySigner<GameCultProviderHealthIdentity>,
        activation_signer: IdunnRuntimeActivationSigner,
    }

    impl TestService {
        fn incarnation(&self) -> Result<IncarnationRef> {
            IncarnationRef::of(&self.projection.expected)
        }

        fn signed_presence<F>(&self, sequence: u64, edit: F) -> Result<Vec<u8>>
        where
            F: FnOnce(&mut GameCultRuntimePresenceHealthRecord),
        {
            let expected = &self.projection.expected;
            let activation = self.projection.activation.as_ref().unwrap();
            let mut record = GameCultRuntimePresenceHealthRecord {
                schema_version: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
                target: expected.target.clone(),
                expected_projection_sha256: expected.canonical_sha256()?,
                plan_id: expected.plan_id.clone(),
                incarnation_id: expected.incarnation_id.clone(),
                sealed_release_id: expected.sealed_release_id.clone(),
                activation_witness_sha256: activation.canonical_sha256()?,
                state_schema_generation: expected.state_schema_generation.clone(),
                state_contract_sha256: expected.state_contract_sha256.clone(),
                runtime_id: expected.runtime_id.clone(),
                runtime_instance_id: activation.runtime_instance_id.clone(),
                bound_endpoint: expected
                    .route
                    .as_ref()
                    .map(|route| route.candidate_endpoint.clone()),
                capabilities: expected
                    .capabilities
                    .iter()
                    .map(|capability| GameCultRuntimeCapability {
                        capability: capability.capability.clone(),
                        schema: capability.schema.clone(),
                        compatibility: capability.compatibility.clone(),
                        capacity: capability.minimum_capacity,
                    })
                    .collect(),
                health_contract: expected.health_contract.clone(),
                state: "active".into(),
                detail: "ready".into(),
                write_lease_sha256: self
                    .projection
                    .current_lease
                    .as_ref()
                    .map(IdunnProcessWriteLeaseRecord::canonical_sha256)
                    .transpose()?,
                signer_identity_id: self.provider_signer.entry().identity_id.clone(),
                publisher_sequence: sequence,
                observed_at_unix_millis: NOW - 10,
                signature_algorithm: "ed25519".into(),
                signature: Vec::new(),
                activation_signer_identity_id: activation.activation_signer_identity_id.clone(),
                activation_signature: Vec::new(),
            };
            edit(&mut record);
            let proof_payload = record.canonical_proof_payload()?;
            record.signature = self
                .provider_signer
                .sign::<GameCultRuntimePresenceHealthPurpose>(&proof_payload)
                .signature;
            record.activation_signature = self.activation_signer.sign_presence_proof(&record)?;
            record.validate()?;
            Ok(rmp_serde::to_vec(&record)?)
        }
    }

    struct TestWorld {
        _temp: TempDir,
        projection_path: PathBuf,
        topology_path: PathBuf,
        identity_root: PathBuf,
        idunn_signer: ServiceIdentitySigner<IdunnServiceIdentity>,
        idunn_anchor: ServiceIdentityTrustAnchor,
        odin_signer: ServiceIdentitySigner<OdinTopologyIdentity>,
    }

    impl TestWorld {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let identity_root = temp.path().join("identities");
            let idunn_signer = enroll_service_identity_at::<IdunnServiceIdentity>(
                &identity_root.join("idunn.cc"),
            )?;
            let idunn_anchor = idunn_signer.trust_anchor()?;
            let odin_signer =
                enroll_service_identity_at::<OdinTopologyIdentity>(&identity_root.join("odin.cc"))?;
            Ok(Self {
                projection_path: temp.path().join("idunn-projection.cc"),
                topology_path: temp.path().join("odin-topology.cc"),
                identity_root,
                idunn_signer,
                idunn_anchor,
                odin_signer,
                _temp: temp,
            })
        }

        fn service(
            &self,
            target: &str,
            dependencies: Vec<IdunnExpectedDependency>,
            stateful: bool,
        ) -> Result<TestService> {
            let provider_signer = enroll_service_identity_at::<GameCultProviderHealthIdentity>(
                &self.identity_root.join(format!("{target}-provider.cc")),
            )?;
            let expected = IdunnExpectedIncarnationRecord {
                schema_version: IDUNN_EXPECTED_INCARNATION_SCHEMA.into(),
                target: target.into(),
                plan_id: digest('1'),
                incarnation_id: format!("{target}/generation-1"),
                sealed_release_id: digest('2'),
                source_repository: format!("github.com/GameCult/{target}"),
                source_revision: "3".repeat(40),
                recipe_sha256: digest('4'),
                runtime_id: format!("{target}-runtime"),
                expected_signer_identity_id: provider_signer.entry().identity_id.clone(),
                health_contract: format!("{target}.runtime-health.v1"),
                artifact_sha256: digest('5'),
                state_schema_generation: stateful.then(|| "state-v1".into()),
                state_contract_sha256: stateful.then(|| digest('6')),
                write_lease_required: stateful,
                route: Some(IdunnExpectedRoute {
                    route_id: format!("{target}-route"),
                    transport: "tcp".into(),
                    stable_endpoint: format!("tcp://{target}.internal:1000"),
                    candidate_endpoint: format!("tcp://127.0.0.1:{}", target.len() + 10_000),
                }),
                capabilities: vec![IdunnExpectedCapability {
                    capability: "data".into(),
                    schema: "data.v1".into(),
                    compatibility: "v1".into(),
                    minimum_capacity: 1,
                }],
                dependencies,
            };
            expected.validate()?;
            let launch = IdunnRuntimeActivationLaunch::issue(
                &expected,
                digest('7'),
                NOW - 20,
                &self.idunn_signer,
            )?;
            let activation = launch.activation().clone();
            let mut credential = Vec::new();
            let emitted = launch.write_credential(&mut credential)?;
            ensure!(
                emitted == activation,
                "activation launch changed while emitted"
            );
            let activation_signer =
                IdunnRuntimeActivationSigner::from_credential_reader(credential.as_slice())?;
            let provider_anchor = GameCultServiceTrustAnchorRecord {
                schema_version: GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA.into(),
                trust_anchor_id: runtime_presence_anchor_id(target),
                service_id: target.into(),
                runtime_id: expected.runtime_id.clone(),
                signer_identity_id: provider_signer.entry().identity_id.clone(),
                signer_public_key: provider_signer.entry().public_key.clone(),
                signature_algorithm: "ed25519".into(),
                signing_purpose: GAMECULT_RUNTIME_PRESENCE_HEALTH_SIGNING_PURPOSE.into(),
                signed_schema: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
                binding_authority: "root".into(),
                bound_at_unix_millis: NOW - 100,
                expires_at_unix_millis: None,
                private_state_exposed: false,
            };
            let current_lease = if stateful {
                Some(IdunnProcessWriteLeaseRecord {
                    schema_version: IDUNN_PROCESS_WRITE_LEASE_SCHEMA.into(),
                    target: target.into(),
                    expected_projection_sha256: expected.canonical_sha256()?,
                    plan_id: expected.plan_id.clone(),
                    incarnation_id: expected.incarnation_id.clone(),
                    sealed_release_id: expected.sealed_release_id.clone(),
                    activation_witness_sha256: activation.canonical_sha256()?,
                    state_schema_generation: expected.state_schema_generation.clone().unwrap(),
                    state_contract_sha256: expected.state_contract_sha256.clone().unwrap(),
                    runtime_id: expected.runtime_id.clone(),
                    runtime_instance_id: activation.runtime_instance_id.clone(),
                    warming_presence_sha256: digest('8'),
                    lease_epoch: 1,
                    issued_at_unix_millis: NOW - 5,
                })
            } else {
                None
            };
            let projection = IdunnRuntimeProjection {
                expected,
                provider_anchor: Some(provider_anchor),
                activation: Some(activation),
                current_lease,
            };
            projection.validate()?;
            self.publish_projection(&projection)?;
            Ok(TestService {
                projection,
                provider_signer,
                activation_signer,
            })
        }

        /// Remove one incarnation's records, leaving every other incarnation
        /// of the same target and the target's anchor in place.
        fn withdraw_projection(&self, incarnation: &IncarnationRef) -> Result<()> {
            let store = SingleFileMessagePackBackingStore::new(&self.projection_path);
            let current = store.pull_all_read_only_snapshot()?;
            let key = incarnation.key();
            let next: Vec<_> = current
                .iter()
                .filter(|envelope| envelope.key != key)
                .cloned()
                .collect();
            ensure!(
                store.compare_exchange_snapshot(&current, &next)?,
                "test projection CAS failed"
            );
            Ok(())
        }

        fn publish_projection(&self, projection: &IdunnRuntimeProjection) -> Result<()> {
            let store = SingleFileMessagePackBackingStore::new(&self.projection_path);
            let current = read_regular_file_snapshot(&self.projection_path)?.unwrap_or_default();
            let anchor_key = runtime_presence_anchor_id(&projection.expected.target);
            let incarnation_key = IncarnationRef::of(&projection.expected)?.key();
            let mut next: Vec<_> = current
                .iter()
                .filter(|envelope| {
                    envelope.key != incarnation_key
                        && !(envelope.r#type == GameCultServiceTrustAnchorRecord::TYPE
                            && envelope.key == anchor_key)
                })
                .cloned()
                .collect();
            next.push(CultCacheEnvelope {
                key: incarnation_key.clone(),
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: projection.expected.canonical_bytes()?,
                stored_at: rfc3339_millis(NOW - 30)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            });
            if let Some(anchor) = &projection.provider_anchor {
                next.push(CultCacheEnvelope {
                    key: anchor_key,
                    r#type: GameCultServiceTrustAnchorRecord::TYPE.into(),
                    payload: rmp_serde::to_vec(anchor)?,
                    stored_at: rfc3339_millis(anchor.bound_at_unix_millis)?,
                    schema_id: Some(GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA.into()),
                });
            }
            if let Some(activation) = &projection.activation {
                next.push(CultCacheEnvelope {
                    key: incarnation_key.clone(),
                    r#type: IdunnRuntimeActivationRecord::TYPE.into(),
                    payload: activation.canonical_bytes()?,
                    stored_at: rfc3339_millis(activation.issued_at_unix_millis)?,
                    schema_id: Some(IDUNN_RUNTIME_ACTIVATION_SCHEMA.into()),
                });
            }
            if let Some(lease) = &projection.current_lease {
                next.push(CultCacheEnvelope {
                    key: incarnation_key.clone(),
                    r#type: IdunnProcessWriteLeaseRecord::TYPE.into(),
                    payload: lease.canonical_bytes()?,
                    stored_at: rfc3339_millis(lease.issued_at_unix_millis)?,
                    schema_id: Some(IDUNN_PROCESS_WRITE_LEASE_SCHEMA.into()),
                });
            }
            ensure!(
                store.compare_exchange_snapshot(&current, &next)?,
                "test projection CAS failed"
            );
            Ok(())
        }

        fn engine(
            &self,
            now: u64,
        ) -> OdinTopologyAuthority<
            CultCacheIdunnProjectionSource,
            CultCacheOdinTopologyStore,
            &ServiceIdentitySigner<OdinTopologyIdentity>,
            FixedClock,
        > {
            OdinTopologyAuthority::new(
                CultCacheIdunnProjectionSource::new(&self.projection_path),
                CultCacheOdinTopologyStore::new(&self.topology_path),
                &self.odin_signer,
                FixedClock(now),
                self.idunn_anchor.clone(),
                AuthenticationPolicy::default(),
            )
        }

        fn replace_provider_generation(&self, service: &mut TestService) -> Result<()> {
            self.withdraw_projection(&service.incarnation()?)?;
            service.projection.expected.plan_id = digest('9');
            service.projection.expected.incarnation_id =
                format!("{}/generation-2", service.projection.expected.target);
            service.projection.expected.validate()?;
            let launch = IdunnRuntimeActivationLaunch::issue(
                &service.projection.expected,
                digest('a'),
                NOW + 10,
                &self.idunn_signer,
            )?;
            service.projection.activation = Some(launch.activation().clone());
            service.projection.current_lease = None;
            self.publish_projection(&service.projection)
        }

        /// A continuity restart: the same Expected, a new activation and a new
        /// activation key, as Idunn issues when it relaunches the installed body.
        fn restart_activation(&self, service: &mut TestService, issued_at: u64) -> Result<()> {
            let launch = IdunnRuntimeActivationLaunch::issue(
                &service.projection.expected,
                digest('b'),
                issued_at,
                &self.idunn_signer,
            )?;
            let activation = launch.activation().clone();
            let mut credential = Vec::new();
            launch.write_credential(&mut credential)?;
            service.activation_signer =
                IdunnRuntimeActivationSigner::from_credential_reader(credential.as_slice())?;
            service.projection.activation = Some(activation);
            self.publish_projection(&service.projection)
        }
    }

    fn digest(byte: char) -> String {
        format!("sha256-{}", byte.to_string().repeat(64))
    }

    fn decode_signed(bytes: &[u8]) -> Result<OdinRuntimeTopologyCorrelationRecord> {
        Ok(OdinRuntimeTopologyCorrelationRecord::decode_canonical_signed_payload(bytes)?.0)
    }

    #[test]
    fn partial_or_mismatched_projection_remains_signed_expected_only() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), false)?;
        service.projection.activation = None;
        let anchor = service.projection.provider_anchor.as_mut().unwrap();
        anchor.trust_anchor_id = "root/other/runtime-presence".into();
        anchor.service_id = "other".into();
        world.publish_projection(&service.projection)?;

        let bytes = world.engine(NOW).refresh(&service.incarnation()?)?.unwrap();
        let record = decode_signed(&bytes)?;
        assert!(record.expected);
        assert!(!record.present);
        assert!(!record.ready);
        assert!(record.signed_presence_sha256.is_none());
        let codes: Vec<_> = record
            .disagreements
            .iter()
            .map(|value| value.code.as_str())
            .collect();
        assert!(codes.contains(&"current-activation-missing"));
        assert!(codes.contains(&"provider-service-id"));
        assert!(codes.contains(&"provider-trust-anchor-id"));
        assert!(codes.contains(&"signed-presence-missing"));
        Ok(())
    }

    #[test]
    fn authenticated_disagreement_is_present_but_not_ready() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let presence = service.signed_presence(1, |record| {
            record.health_contract = "ghostlight.other-health.v1".into();
        })?;

        let record = decode_signed(&world.engine(NOW).admit_presence(
            "ghostlight",
            &presence,
            NOW,
        )?)?;
        assert!(record.present);
        assert!(!record.ready);
        assert!(
            record
                .disagreements
                .iter()
                .any(|value| value.code == "health-contract")
        );
        Ok(())
    }

    #[test]
    fn exact_active_presence_and_current_lease_are_ready() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), true)?;
        let presence = service.signed_presence(1, |_| {})?;

        let record = decode_signed(&world.engine(NOW).admit_presence(
            "ghostlight",
            &presence,
            NOW,
        )?)?;
        assert!(record.present);
        assert!(record.ready);
        assert_eq!(
            record.observed_write_lease_sha256,
            service
                .projection
                .current_lease
                .as_ref()
                .map(IdunnProcessWriteLeaseRecord::canonical_sha256)
                .transpose()?
        );
        Ok(())
    }

    #[test]
    fn stale_projected_lease_is_visible_while_candidate_warming_is_present() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), true)?;
        let stale = service.projection.current_lease.as_mut().unwrap();
        stale.expected_projection_sha256 = digest('a');
        stale.plan_id = digest('b');
        stale.incarnation_id = "ghostlight/incumbent".into();
        stale.sealed_release_id = digest('c');
        stale.activation_witness_sha256 = digest('d');
        stale.runtime_instance_id = digest('e');
        world.publish_projection(&service.projection)?;
        let warming = service.signed_presence(1, |record| {
            record.state = "warming".into();
            record.detail = "starting".into();
            record.write_lease_sha256 = None;
        })?;

        let record = decode_signed(&world.engine(NOW).admit_presence(
            "ghostlight",
            &warming,
            NOW,
        )?)?;
        assert!(record.present);
        assert!(!record.ready);
        assert_eq!(record.observed_presence_state.as_deref(), Some("warming"));
        assert!(record.observed_write_lease_sha256.is_none());
        assert!(
            record
                .disagreements
                .iter()
                .any(|value| value.code == "projected-write-lease")
        );
        Ok(())
    }

    #[test]
    fn provider_sequence_admission_is_monotonic_and_exact_retry_is_idempotent() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let sequence_two = service.signed_presence(2, |_| {})?;
        let engine = world.engine(NOW);

        let first = engine.admit_presence("ghostlight", &sequence_two, NOW)?;
        let duplicate = engine.admit_presence("ghostlight", &sequence_two, NOW + 60_000)?;
        assert_eq!(duplicate, first);
        assert_eq!(
            engine.current_signed_correlation(&service.incarnation()?)?,
            Some(first)
        );

        let lower = service.signed_presence(1, |_| {})?;
        assert!(engine.admit_presence("ghostlight", &lower, NOW).is_err());
        let reused = service.signed_presence(2, |record| record.detail = "different".into())?;
        assert!(engine.admit_presence("ghostlight", &reused, NOW).is_err());

        let entries = SingleFileMessagePackBackingStore::new(&world.topology_path)
            .pull_all_read_only_snapshot()?;
        let stored = unique_envelope(
            &entries,
            GameCultRuntimePresenceHealthRecord::TYPE,
            &presence_store_key(
                &service.incarnation()?,
                &service.projection.expected.expected_signer_identity_id,
            ),
        )?
        .unwrap();
        assert_eq!(stored.payload, sequence_two);
        assert_eq!(parse_rfc3339_millis(&stored.stored_at)?, NOW);
        Ok(())
    }

    /// Idunn relaunches at this time; the previous activation's presence was
    /// received at `NOW`, beyond the skew window, as on yggdrasil 2026-09-29.
    const RESTART: u64 = NOW + 10_000;

    fn stored_presence_payload(world: &TestWorld, service: &TestService) -> Result<Vec<u8>> {
        let entries = SingleFileMessagePackBackingStore::new(&world.topology_path)
            .pull_all_read_only_snapshot()?;
        Ok(unique_envelope(
            &entries,
            GameCultRuntimePresenceHealthRecord::TYPE,
            &presence_store_key(
                &service.incarnation()?,
                &service.projection.expected.expected_signer_identity_id,
            ),
        )?
        .context("no stored presence")?
        .payload
        .clone())
    }

    #[test]
    fn a_restarted_activation_counts_its_publisher_sequence_from_one() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), false)?;
        world.engine(NOW).admit_presence(
            "ghostlight",
            &service.signed_presence(5, |_| {})?,
            NOW,
        )?;

        world.restart_activation(&mut service, RESTART)?;
        let restarted = service.signed_presence(1, |record| {
            record.observed_at_unix_millis = RESTART + 10;
        })?;
        let record = decode_signed(&world.engine(RESTART + 20).admit_presence(
            "ghostlight",
            &restarted,
            RESTART + 20,
        )?)?;
        assert!(record.present);
        assert!(record.ready);
        assert_eq!(stored_presence_payload(&world, &service)?, restarted);
        Ok(())
    }

    #[test]
    fn the_stored_presence_is_reauthenticated_at_its_own_received_time() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let admitted = service.signed_presence(5, |_| {})?;
        world
            .engine(NOW)
            .admit_presence("ghostlight", &admitted, NOW)?;

        // Forty seconds on, the stored presence is far outside the skew window
        // of the incoming time, but it is the same activation's own count and
        // must still be judged as of when Odin received it.
        let later = NOW + 40_000;
        let lower = service.signed_presence(4, |record| {
            record.observed_at_unix_millis = later - 10;
        })?;
        let error = world
            .engine(later)
            .admit_presence("ghostlight", &lower, later)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("reordered"),
            "refused for the wrong reason: {error:#}"
        );
        assert_eq!(stored_presence_payload(&world, &service)?, admitted);
        Ok(())
    }

    #[test]
    fn a_stale_stored_presence_never_blocks_a_current_claim() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), false)?;
        world.engine(NOW).admit_presence(
            "ghostlight",
            &service.signed_presence(3, |_| {})?,
            NOW,
        )?;

        world.restart_activation(&mut service, RESTART)?;
        let before = decode_signed(
            &world
                .engine(RESTART + 20)
                .refresh(&service.incarnation()?)?
                .unwrap(),
        )?;
        assert!(!before.present);
        assert!(
            before
                .disagreements
                .iter()
                .any(|value| value.code == "stored-presence-not-current")
        );

        // The same sequence the stale presence carried is neither a reorder
        // nor a reuse: it is another publisher's count.
        let current = service.signed_presence(3, |record| {
            record.observed_at_unix_millis = RESTART + 10;
        })?;
        let record = decode_signed(&world.engine(RESTART + 20).admit_presence(
            "ghostlight",
            &current,
            RESTART + 20,
        )?)?;
        assert!(record.present);
        assert!(record.ready);
        assert_eq!(stored_presence_payload(&world, &service)?, current);
        Ok(())
    }

    #[test]
    fn a_claim_that_does_not_authenticate_under_the_current_activation_is_refused() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), false)?;
        let admitted = service.signed_presence(1, |_| {})?;
        world
            .engine(NOW)
            .admit_presence("ghostlight", &admitted, NOW)?;
        // Signed by the activation Idunn is about to replace, with a fresh
        // observation time and a higher sequence than anything stored.
        let superseded = service.signed_presence(9, |record| {
            record.observed_at_unix_millis = RESTART + 10;
        })?;

        world.restart_activation(&mut service, RESTART)?;
        assert!(
            world
                .engine(RESTART + 20)
                .admit_presence("ghostlight", &superseded, RESTART + 20)
                .is_err()
        );
        assert_eq!(stored_presence_payload(&world, &service)?, admitted);
        Ok(())
    }

    fn is_refused(error: &anyhow::Error) -> bool {
        error.downcast_ref::<PresenceAuthorityRefused>().is_some()
    }

    /// A host whose clock has not reached the anchor's binding (booting before
    /// time sync) is retried, not refused: the same claim lands once the clock
    /// catches up. The anchor is bound at NOW - 100.
    #[test]
    fn a_clock_before_the_anchors_binding_is_retried_not_refused() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let claim = service.signed_presence(1, |_| {})?;
        let error = world
            .engine(NOW - 200)
            .admit_presence("ghostlight", &claim, NOW - 200)
            .unwrap_err();
        assert!(!is_refused(&error), "{error:#}");
        world
            .engine(NOW)
            .admit_presence("ghostlight", &claim, NOW)?;
        Ok(())
    }

    /// The clock exemption is only for the binding time. An anchor that has
    /// expired, or one that also disagrees with Expected, is a refusal.
    #[test]
    fn only_a_clock_before_the_binding_is_exempt_from_refusal() -> Result<()> {
        let world = TestWorld::new()?;
        let mut service = world.service("ghostlight", Vec::new(), false)?;
        let claim = service.signed_presence(1, |_| {})?;

        service.projection.provider_anchor.as_mut().unwrap().expires_at_unix_millis =
            Some(NOW - 50);
        world.publish_projection(&service.projection)?;
        let error = world
            .engine(NOW)
            .admit_presence("ghostlight", &claim, NOW)
            .unwrap_err();
        assert!(is_refused(&error), "expired: {error:#}");

        service.projection.provider_anchor.as_mut().unwrap().expires_at_unix_millis = None;
        service.projection.provider_anchor.as_mut().unwrap().runtime_id = "other-runtime".into();
        world.publish_projection(&service.projection)?;
        let error = world
            .engine(NOW - 200)
            .admit_presence("ghostlight", &claim, NOW - 200)
            .unwrap_err();
        assert!(is_refused(&error), "early and mismatched: {error:#}");
        Ok(())
    }

    /// The clock exemption belongs to a claim being admitted. A refresh has no
    /// claim to refuse: with the clock before the binding it still writes the
    /// incarnation's correlation, carrying the time disagreement, and neither
    /// fails nor is refused.
    #[test]
    fn a_refresh_before_the_anchors_binding_records_the_time_disagreement() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let signed = world
            .engine(NOW - 200)
            .refresh(&service.incarnation()?)?
            .expect("Idunn projects the incarnation");
        let correlation = decode_signed(&signed)?;
        assert!(
            correlation
                .disagreements
                .iter()
                .any(|disagreement| disagreement.code == PROVIDER_ANCHOR_TIME_CODE),
            "{:?}",
            correlation.disagreements
        );
        assert!(!correlation.ready);
        Ok(())
    }

    fn snapshot_with_stored_presence(
        service: &TestService,
        stored: AdmittedPresence,
    ) -> Result<OdinStoreSnapshot> {
        Ok(OdinStoreSnapshot {
            query: OdinStoreQuery {
                incarnation: service.incarnation()?,
                provider_signer_identity_id: service
                    .projection
                    .expected
                    .expected_signer_identity_id
                    .clone(),
                dependencies: Vec::new(),
            },
            store_absent: false,
            presence: Some(stored),
            admitted_activation: None,
            correlation: None,
            dependency_correlations: BTreeMap::new(),
        })
    }

    /// A stored presence that names the current activation but no longer
    /// authenticates at its own received time is an error, not "another
    /// publisher": the claim must not slip past that publisher's sequence.
    #[test]
    fn a_same_activation_stored_presence_that_no_longer_authenticates_is_an_error() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let later = NOW + 3_600_000;
        let engine = world.engine(later);
        let (authority, _) =
            classify_runtime_authority(&service.projection, &world.idunn_anchor, later)?;
        // Observed at NOW but received an hour later: outside the skew window
        // at its own received time.
        let stored = AdmittedPresence::new(service.signed_presence(5, |_| {})?, later)?;
        let snapshot = snapshot_with_stored_presence(&service, stored)?;
        let claim = service.signed_presence(6, |record| {
            record.observed_at_unix_millis = later - 10;
        })?;

        let error = engine
            .select_presence(&snapshot, Some((&claim, later)), authority.as_ref(), later)
            .err()
            .context("a same-activation presence that fails authentication was ignored")?;
        assert!(
            format!("{error:#}").contains("no longer authenticates"),
            "refused for the wrong reason: {error:#}"
        );
        Ok(())
    }

    /// A stored presence that cannot be decoded names no activation, so it is
    /// another publisher's and a fresh claim supersedes it.
    #[test]
    fn an_undecodable_stored_presence_is_another_publisher_and_is_superseded() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let engine = world.engine(NOW);
        let (authority, _) =
            classify_runtime_authority(&service.projection, &world.idunn_anchor, NOW)?;
        let stored = AdmittedPresence::new(vec![0xc1], NOW)?;
        let snapshot = snapshot_with_stored_presence(&service, stored)?;
        let claim = service.signed_presence(1, |_| {})?;

        let selected =
            engine.select_presence(&snapshot, Some((&claim, NOW)), authority.as_ref(), NOW)?;
        assert!(matches!(
            selected,
            SelectedPresence::Current {
                replacement: Some(_),
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_refresh_that_observes_nothing_new_does_not_burn_a_publisher_sequence() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let engine = world.engine(NOW);

        let first = decode_signed(&engine.admit_presence(
            "ghostlight",
            &service.signed_presence(1, |_| {})?,
            NOW,
        )?)?;
        assert_eq!(first.publisher_sequence, 1);

        // Odin refreshes on a timer. Reserving before the dedupe made every
        // idle tick advance the mark and fsync the store, so the sequence Idunn
        // sees would jump by however long Odin had been idle rather than by the
        // number of observations that actually changed.
        for _ in 0..3 {
            let idle = decode_signed(&engine.refresh(&service.incarnation()?)?.unwrap())?;
            assert_eq!(idle.publisher_sequence, 1);
        }

        let second = decode_signed(&engine.admit_presence(
            "ghostlight",
            &service.signed_presence(2, |_| {})?,
            NOW + 1,
        )?)?;
        assert_eq!(second.publisher_sequence, 2);
        Ok(())
    }

    #[test]
    fn restart_rehydrates_exact_bytes_without_retimestamping() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let presence = service.signed_presence(1, |_| {})?;
        let first = world
            .engine(NOW)
            .admit_presence("ghostlight", &presence, NOW)?;

        let after_restart = world
            .engine(NOW + 100)
            .refresh(&service.incarnation()?)?
            .unwrap();
        assert_eq!(after_restart, first);
        assert_eq!(decode_signed(&after_restart)?.observed_at_unix_millis, NOW);
        Ok(())
    }

    #[test]
    fn withdrawn_expected_removes_current_correlation_but_preserves_presence_history() -> Result<()>
    {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let presence = service.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);
        engine.admit_presence("ghostlight", &presence, NOW)?;
        assert!(
            engine
                .current_signed_correlation(&service.incarnation()?)?
                .is_some()
        );

        world.withdraw_projection(&service.incarnation()?)?;
        assert!(
            engine
                .current_signed_correlation(&service.incarnation()?)?
                .is_none()
        );

        let entries = SingleFileMessagePackBackingStore::new(&world.topology_path)
            .pull_all_read_only_snapshot()?;
        assert!(entries.iter().any(|entry| {
            entry.r#type == GameCultRuntimePresenceHealthRecord::TYPE && entry.payload == presence
        }));
        assert!(!entries.iter().any(|entry| {
            entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                && entry.key.starts_with("ghostlight@")
        }));
        Ok(())
    }

    #[test]
    fn absent_projection_file_preserves_existing_correlation_and_returns_unreadable() -> Result<()>
    {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let presence = service.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);
        engine.admit_presence("ghostlight", &presence, NOW)?;
        assert!(
            engine
                .current_signed_correlation(&service.incarnation()?)?
                .is_some()
        );

        std::fs::remove_file(&world.projection_path)?;
        let err = engine
            .current_signed_correlation(&service.incarnation()?)
            .expect_err("absent projection file must be treated as transient unreadable");
        assert!(
            err.is::<ProjectionUnreadable>(),
            "expected ProjectionUnreadable, got {err:?}"
        );

        let entries = SingleFileMessagePackBackingStore::new(&world.topology_path)
            .pull_all_read_only_snapshot()?;
        assert!(entries.iter().any(|entry| {
            entry.r#type == GameCultRuntimePresenceHealthRecord::TYPE && entry.payload == presence
        }));
        assert!(entries.iter().any(|entry| {
            entry.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE
                && entry.key.starts_with("ghostlight@")
        }));

        // admit_presence also classifies FileAbsent as ProjectionUnreadable.
        let admit_err = engine
            .admit_presence("ghostlight", &presence, NOW + 1)
            .expect_err("admit_presence on absent projection file must return ProjectionUnreadable");
        assert!(
            admit_err.is::<ProjectionUnreadable>(),
            "expected ProjectionUnreadable from admit_presence, got {admit_err:?}"
        );
        Ok(())
    }

    #[test]
    fn dependency_file_absent_aborts_reconcile_without_degrading_or_burning_watermark() -> Result<()>
    {
        struct ProviderFileAbsentSource {
            inner: CultCacheIdunnProjectionSource,
            provider_target: String,
        }
        impl IdunnProjectionSource for ProviderFileAbsentSource {
            fn projections(&self, target: &str) -> Result<Vec<IdunnRuntimeProjection>> {
                self.inner.projections(target)
            }
            fn lookup_projection_state(
                &self,
                incarnation: &IncarnationRef,
            ) -> Result<ProjectionLookup> {
                if incarnation.target == self.provider_target {
                    return Ok(ProjectionLookup::FileAbsent);
                }
                self.inner.lookup_projection_state(incarnation)
            }
        }

        let world = TestWorld::new()?;
        let provider = world.service("provider", Vec::new(), false)?;
        let dep = IdunnExpectedDependency {
            kind: "required".into(),
            capability: "data".into(),
            schema: "data.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: Some("provider".into()),
            provider_authority: Some("managed-incarnation".into()),
            provider_expected_projection_sha256: Some(
                provider.projection.expected.canonical_sha256()?,
            ),
            provider_endpoint: None,
        };
        let consumer = world.service("consumer", vec![dep], false)?;
        let engine = world.engine(NOW);
        let p_pres = provider.signed_presence(1, |_| {})?;
        let c_pres = consumer.signed_presence(1, |_| {})?;
        engine.admit_presence("provider", &p_pres, NOW)?;
        let ready_bytes = engine.admit_presence("consumer", &c_pres, NOW)?;
        let ready_before = decode_signed(&ready_bytes)?;
        assert!(ready_before.ready);
        let seq_before = ready_before.publisher_sequence;

        let flaky_engine = OdinTopologyAuthority::new(
            ProviderFileAbsentSource {
                inner: CultCacheIdunnProjectionSource::new(&world.projection_path),
                provider_target: "provider".into(),
            },
            CultCacheOdinTopologyStore::new(&world.topology_path),
            &world.odin_signer,
            FixedClock(NOW + 10),
            world.idunn_anchor.clone(),
            AuthenticationPolicy::default(),
        );
        let err = flaky_engine
            .refresh(&consumer.incarnation()?)
            .expect_err("transient FileAbsent on dependency must abort reconcile");
        assert!(
            err.is::<ProjectionUnreadable>(),
            "expected ProjectionUnreadable, got {err:?}"
        );

        // Also verify real anyhow `.context(ProjectionUnreadable)` I/O error
        // on dependency lookup aborts reconcile without degrading or burning watermark.
        struct ProviderUnreadableSource {
            inner: CultCacheIdunnProjectionSource,
            provider_target: String,
        }
        impl IdunnProjectionSource for ProviderUnreadableSource {
            fn projections(&self, target: &str) -> Result<Vec<IdunnRuntimeProjection>> {
                self.inner.projections(target)
            }
            fn lookup_projection_state(
                &self,
                incarnation: &IncarnationRef,
            ) -> Result<ProjectionLookup> {
                if incarnation.target == self.provider_target {
                    return Err(anyhow::Error::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    ))
                    .context("permission denied reading provider projection")
                    .context(ProjectionUnreadable));
                }
                self.inner.lookup_projection_state(incarnation)
            }
        }
        let unreadable_engine = OdinTopologyAuthority::new(
            ProviderUnreadableSource {
                inner: CultCacheIdunnProjectionSource::new(&world.projection_path),
                provider_target: "provider".into(),
            },
            CultCacheOdinTopologyStore::new(&world.topology_path),
            &world.odin_signer,
            FixedClock(NOW + 11),
            world.idunn_anchor.clone(),
            AuthenticationPolicy::default(),
        );
        let u_err = unreadable_engine
            .refresh(&consumer.incarnation()?)
            .expect_err("ProjectionUnreadable on dependency must abort reconcile");
        assert!(
            u_err.is::<ProjectionUnreadable>(),
            "expected ProjectionUnreadable, got {u_err:?}"
        );

        // Stored ready correlation and publisher watermark must remain untouched.
        let snapshot_entries = SingleFileMessagePackBackingStore::new(&world.topology_path)
            .pull_all_read_only_snapshot()?;
        let watermark_entry =
            unique_envelope(&snapshot_entries, TOPOLOGY_PUBLISHER_WATERMARK_TYPE, "consumer")?
                .expect("consumer watermark record must exist");
        let watermark_seq = decode_publisher_watermark("consumer", watermark_entry)?;
        assert_eq!(watermark_seq, seq_before);

        let after_bytes = engine
            .current_signed_correlation(&consumer.incarnation()?)?
            .expect("consumer correlation must remain stored");
        let after = decode_signed(&after_bytes)?;
        assert!(after.ready);
        assert_eq!(after.publisher_sequence, seq_before);
        Ok(())
    }

    #[test]
    fn dependencies_consume_only_exact_current_admitted_correlations() -> Result<()> {
        let world = TestWorld::new()?;
        let mut provider = world.service("provider", Vec::new(), false)?;
        let provider_expected_sha256 = provider.projection.expected.canonical_sha256()?;
        let provider_endpoint = provider
            .projection
            .expected
            .route
            .as_ref()
            .unwrap()
            .stable_endpoint
            .clone();
        let requirement = IdunnExpectedDependency {
            kind: "required".into(),
            capability: "data".into(),
            schema: "data.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: Some("provider".into()),
            provider_authority: Some("managed-incarnation".into()),
            provider_expected_projection_sha256: Some(provider_expected_sha256),
            provider_endpoint: Some(provider_endpoint),
        };
        let consumer = world.service("consumer", vec![requirement], false)?;
        let provider_presence = provider.signed_presence(1, |_| {})?;
        let consumer_presence = consumer.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);

        engine.admit_presence("provider", &provider_presence, NOW)?;
        let ready = decode_signed(&engine.admit_presence("consumer", &consumer_presence, NOW)?)?;
        assert!(ready.ready);
        assert!(ready.dependencies[0].ready);
        assert!(ready.dependencies[0].provider_evidence_sha256.is_some());

        world.replace_provider_generation(&mut provider)?;
        let no_longer_exact = decode_signed(&engine.refresh(&consumer.incarnation()?)?.unwrap())?;
        assert!(no_longer_exact.present);
        assert!(!no_longer_exact.ready);
        assert!(!no_longer_exact.dependencies[0].ready);
        assert!(
            no_longer_exact.dependencies[0]
                .provider_evidence_sha256
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn only_optional_or_ready_dependencies_permit_readiness() {
        assert!(!dependency_permits_ready("required", false));
        assert!(!dependency_permits_ready("shared-infrastructure", false));
        assert!(!dependency_permits_ready("private", false));
        assert!(!dependency_permits_ready("external-operator-binding", false));
        assert!(dependency_permits_ready("required", true));
        assert!(dependency_permits_ready("optional", false));
        assert!(dependency_permits_ready("external-operator-binding", true));
    }

    #[test]
    fn stale_stored_presence_ages_out_on_refresh_even_when_dependency_heartbeats() -> Result<()> {
        let world = TestWorld::new()?;
        let provider = world.service("provider", Vec::new(), false)?;
        let provider_expected_sha256 = provider.projection.expected.canonical_sha256()?;
        let provider_endpoint = provider
            .projection
            .expected
            .route
            .as_ref()
            .unwrap()
            .stable_endpoint
            .clone();
        let requirement = IdunnExpectedDependency {
            kind: "required".into(),
            capability: "data".into(),
            schema: "data.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: Some("provider".into()),
            provider_authority: Some("managed-incarnation".into()),
            provider_expected_projection_sha256: Some(provider_expected_sha256),
            provider_endpoint: Some(provider_endpoint),
        };
        let consumer = world.service("consumer", vec![requirement], false)?;

        let provider_p1 = provider.signed_presence(1, |_| {})?;
        let consumer_p1 = consumer.signed_presence(1, |_| {})?;
        world
            .engine(NOW)
            .admit_presence("provider", &provider_p1, NOW)?;
        let ready = decode_signed(&world.engine(NOW).admit_presence(
            "consumer",
            &consumer_p1,
            NOW,
        )?)?;
        assert!(ready.present && ready.ready);
        assert_eq!(ready.publisher_sequence, 1);

        // Advance well past presence_maximum_age_millis (30_000 ms). The
        // dependency heartbeats fresh, changing its correlation hash, while the
        // consumer died and sent no new presence.
        let later = NOW + 60_000;
        let provider_p2 = provider.signed_presence(2, |record| {
            record.observed_at_unix_millis = later - 10;
        })?;
        world
            .engine(later)
            .admit_presence("provider", &provider_p2, later)?;

        let expired = decode_signed(
            &world
                .engine(later)
                .refresh(&consumer.incarnation()?)?
                .unwrap(),
        )?;
        assert!(
            !expired.present && !expired.ready,
            "dead provider must not be re-certified present/ready: {expired:?}"
        );
        assert!(expired.signed_presence_sha256.is_none());
        assert!(
            expired
                .disagreements
                .iter()
                .any(|value| value.code == "stored-presence-expired"),
            "{:?}",
            expired.disagreements
        );
        assert_eq!(expired.publisher_sequence, 2);

        // Subsequent refreshes while still dead must not burn watermarks.
        for offset in [250, 500, 1_000] {
            let steady = decode_signed(
                &world
                    .engine(later + offset)
                    .refresh(&consumer.incarnation()?)?
                    .unwrap(),
            )?;
            assert!(!steady.present && !steady.ready);
            assert_eq!(steady.publisher_sequence, 2);
        }

        // Replaying the dead provider's exact old presence bytes after expiry
        // must also be rejected rather than reviving it.
        assert!(
            world
                .engine(later)
                .admit_presence("consumer", &consumer_p1, later)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn bound_external_operator_dependency_reconciles_ready_without_burning_watermarks()
    -> Result<()> {
        let world = TestWorld::new()?;
        let external = IdunnExpectedDependency {
            kind: "external-operator-binding".into(),
            capability: "heimdall.command_boundary".into(),
            schema: "heimdall.command_boundary.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: Some("heimdall".into()),
            provider_authority: Some("external-operator-binding".into()),
            provider_expected_projection_sha256: None,
            provider_endpoint: Some("rudp://10.77.0.1:17874".into()),
        };
        let consumer = world.service("ghostlight", vec![external], false)?;
        let presence = consumer.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);

        let bytes = engine.admit_presence("ghostlight", &presence, NOW)?;
        let record = decode_signed(&bytes)?;
        assert!(record.present && record.ready);
        assert_eq!(record.dependencies.len(), 1);
        assert!(record.dependencies[0].ready);
        assert_eq!(record.dependencies[0].observed_capacity, Some(1));
        assert_eq!(
            record.dependencies[0].provider_evidence_sha256.as_deref(),
            Some(consumer.incarnation()?.expected_sha256.as_str())
        );
        assert_eq!(record.publisher_sequence, 1);

        // Subsequent refreshes must dedupe and burn zero watermarks.
        for _ in 0..3 {
            let idle = decode_signed(&engine.refresh(&consumer.incarnation()?)?.unwrap())?;
            assert!(idle.present && idle.ready);
            assert_eq!(idle.publisher_sequence, 1);
        }
        Ok(())
    }

    #[test]
    fn unbound_external_operator_dependency_stays_not_ready_without_error_or_watermark_burn()
    -> Result<()> {
        let world = TestWorld::new()?;
        let external = IdunnExpectedDependency {
            kind: "external-operator-binding".into(),
            capability: "heimdall.command_boundary".into(),
            schema: "heimdall.command_boundary.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: None,
            provider_authority: None,
            provider_expected_projection_sha256: None,
            provider_endpoint: None,
        };
        let consumer = world.service("ghostlight", vec![external], false)?;
        let presence = consumer.signed_presence(1, |_| {})?;
        let engine = world.engine(NOW);

        let record = decode_signed(&engine.admit_presence("ghostlight", &presence, NOW)?)?;
        assert!(record.present);
        assert!(!record.ready);
        assert!(!record.dependencies[0].ready);
        assert_eq!(record.publisher_sequence, 1);

        let idle = decode_signed(&engine.refresh(&consumer.incarnation()?)?.unwrap())?;
        assert_eq!(idle.publisher_sequence, 1);
        Ok(())
    }

    #[test]
    fn corrupt_optional_provider_projection_degrades_evidence_without_aborting_dependent()
    -> Result<()> {
        let world = TestWorld::new()?;
        let provider = world.service("provider", Vec::new(), false)?;
        let provider_expected_sha256 = provider.projection.expected.canonical_sha256()?;
        let provider_endpoint = provider
            .projection
            .expected
            .route
            .as_ref()
            .unwrap()
            .stable_endpoint
            .clone();
        let optional_dep = IdunnExpectedDependency {
            kind: "optional".into(),
            capability: "data".into(),
            schema: "data.v1".into(),
            compatibility: "v1".into(),
            minimum_capacity: 1,
            startup: "before-promotion".into(),
            provider_id: Some("provider".into()),
            provider_authority: Some("managed-incarnation".into()),
            provider_expected_projection_sha256: Some(provider_expected_sha256),
            provider_endpoint: Some(provider_endpoint),
        };
        let consumer = world.service("consumer", vec![optional_dep], false)?;

        // Corrupt the optional provider's projection payload so decoding it fails.
        let store = SingleFileMessagePackBackingStore::new(&world.projection_path);
        let current = store.pull_all_read_only_snapshot()?;
        let provider_key = provider.incarnation()?.key();
        let tampered: Vec<_> = current
            .iter()
            .cloned()
            .map(|mut entry| {
                if entry.key == provider_key && entry.r#type == IdunnExpectedIncarnationRecord::TYPE
                {
                    entry.payload = vec![0xc1, 0x00];
                }
                entry
            })
            .collect();
        ensure!(store.compare_exchange_snapshot(&current, &tampered)?);

        let consumer_presence = consumer.signed_presence(1, |_| {})?;
        let record = decode_signed(&world.engine(NOW).admit_presence(
            "consumer",
            &consumer_presence,
            NOW,
        )?)?;
        assert!(record.present && record.ready);
        assert!(!record.dependencies[0].ready);
        assert!(record.dependencies[0].provider_evidence_sha256.is_none());
        Ok(())
    }

    #[test]
    fn decode_presence_rejects_oversized_arity_and_deeply_nested_payloads() {
        // 25-element MessagePack array whose 25th element is nested 1,000 levels
        // deep: must be rejected by the arity/depth guards without stack overflow.
        let mut payload = vec![0xdc, 0x00, 25];
        payload.extend(std::iter::repeat_n(0xc0, 24));
        payload.extend(std::iter::repeat_n(0x91, 1_000));
        payload.push(0xc0);
        assert!(decode_presence(&payload).is_err());

        // 24-element MessagePack array with deeply nested 24th element: caught
        // by cultcache_rs::check_payload_depth before serde descends.
        let mut deep_24 = vec![0xdc, 0x00, 24];
        deep_24.extend(std::iter::repeat_n(0xc0, 23));
        deep_24.extend(std::iter::repeat_n(0x91, 1_000));
        deep_24.push(0xc0);
        assert!(decode_presence(&deep_24).is_err());
    }

    #[test]
    fn shape_validation_failure_never_burns_publisher_watermark() -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        // `now = 0` produces a correlation with `observed_at_unix_millis == 0`,
        // which fails `validate_shape`. Pre-reserve validation must reject it
        // BEFORE `reserve_publisher_sequence` touches the store.
        assert!(world.engine(0).refresh(&service.incarnation()?).is_err());
        assert!(
            read_regular_file_snapshot(&world.topology_path)?.is_none(),
            "failed correlation shape validation must not create or advance a watermark"
        );
        Ok(())
    }

    #[test]
    fn projection_and_store_fail_closed_on_directory_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir_path = temp.path().join("not-a-file");
        std::fs::create_dir(&dir_path)?;

        let source = CultCacheIdunnProjectionSource::new(&dir_path);
        assert!(source.projections("odin").is_err());

        let store = CultCacheOdinTopologyStore::new(&dir_path);
        let query = OdinStoreQuery {
            incarnation: IncarnationRef::new("odin", "sha256-0000"),
            provider_signer_identity_id: "id-1".into(),
            dependencies: Vec::new(),
        };
        assert!(store.read(query).is_err());
        assert!(store.reserve_publisher_sequence("odin", 0).is_err());
        assert!(store.retire_legacy_correlations().is_err());
        assert!(
            store
                .withdraw_correlation(&IncarnationRef::new("odin", "sha256-0000"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn missing_file_is_treated_as_absent_while_symlink_fails_closed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let missing = temp.path().join("missing.cc");
        assert!(!regular_file_exists(&missing)?);
        assert!(read_regular_file_snapshot(&missing)?.is_none());

        #[cfg(unix)]
        {
            let target = temp.path().join("target.cc");
            std::fs::write(&target, b"")?;
            let link = temp.path().join("link.cc");
            std::os::unix::fs::symlink(&target, &link)?;
            assert!(regular_file_exists(&link).is_err());
            assert!(CultCacheIdunnProjectionSource::new(&link).projections("odin").is_err());
        }
        Ok(())
    }

    #[test]
    fn durable_admitted_activation_survives_refresh_expiry_and_withdrawal_to_block_rollback()
    -> Result<()> {
        let world = TestWorld::new()?;
        let service = world.service("ghostlight", Vec::new(), false)?;
        let inc = service.incarnation()?;
        let store = SingleFileMessagePackBackingStore::new(&world.topology_path);

        // Admit sequence 5 for activation 1.
        let p5 = service.signed_presence(5, |_| {})?;
        let admitted = decode_signed(&world.engine(NOW).admit_presence("ghostlight", &p5, NOW)?)?;
        assert!(admitted.present && admitted.observed_presence_publisher_sequence == Some(5));

        // Tamper stored presence (both activation_witness_sha256 and activation_signer_identity_id
        // mutated, matching P5.3) so decode_presence field fallback is false.
        let tamper_presence = |path: &Path| -> Result<()> {
            let s = SingleFileMessagePackBackingStore::new(path);
            let before = s.pull_all_read_only_snapshot()?;
            let mut after = before.clone();
            for env in &mut after {
                if env.r#type == GameCultRuntimePresenceHealthRecord::TYPE {
                    let mut rec = decode_presence(&env.payload)?;
                    rec.activation_witness_sha256 = digest('f');
                    rec.activation_signer_identity_id = "other-activation-signer".into();
                    env.payload = rmp_serde::to_vec(&rec)?;
                }
            }
            ensure!(s.compare_exchange_snapshot(&before, &after)?);
            Ok(())
        };

        // Case B1.1: tamper + refresh() (overwrites correlation to present=false) ->
        // subsequent admit_presence(seq=1) MUST still fail closed with PresenceAuthorityRefused.
        tamper_presence(&world.topology_path)?;
        let stale = decode_signed(&world.engine(NOW + 1_000).refresh(&inc)?.unwrap())?;
        assert!(!stale.present);
        let rollback = service.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 2_000)?;
        let err = world
            .engine(NOW + 2_000)
            .admit_presence("ghostlight", &rollback, NOW + 2_000)
            .unwrap_err();
        assert!(
            err.downcast_ref::<PresenceAuthorityRefused>().is_some(),
            "B1.1 must return PresenceAuthorityRefused after refresh(), got: {err:#}"
        );

        // Case B1.3: withdraw_correlation clears correlation, then re-project ->
        // tampered stored presence MUST STILL fail closed with PresenceAuthorityRefused.
        CultCacheOdinTopologyStore::new(&world.topology_path).withdraw_correlation(&inc)?;
        let err_after_withdraw = world
            .engine(NOW + 3_000)
            .admit_presence("ghostlight", &rollback, NOW + 3_000)
            .unwrap_err();
        assert!(
            err_after_withdraw
                .downcast_ref::<PresenceAuthorityRefused>()
                .is_some(),
            "B1.3 must return PresenceAuthorityRefused after withdraw_correlation, got: {err_after_withdraw:#}"
        );

        // Case B1.2: legitimate >30s expiry refresh() + tamper -> MUST fail closed.
        let world_exp = TestWorld::new()?;
        let svc_exp = world_exp.service("ghostlight", Vec::new(), false)?;
        let inc_exp = svc_exp.incarnation()?;
        let p5_exp = svc_exp.signed_presence(5, |_| {})?;
        world_exp
            .engine(NOW)
            .admit_presence("ghostlight", &p5_exp, NOW)?;
        let expired =
            decode_signed(&world_exp.engine(NOW + 60_000).refresh(&inc_exp)?.unwrap())?;
        assert!(!expired.present);
        tamper_presence(&world_exp.topology_path)?;
        let rollback_exp =
            svc_exp.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 61_000)?;
        let err_exp = world_exp
            .engine(NOW + 61_000)
            .admit_presence("ghostlight", &rollback_exp, NOW + 61_000)
            .unwrap_err();
        assert!(
            err_exp
                .downcast_ref::<PresenceAuthorityRefused>()
                .is_some(),
            "B1.2 must return PresenceAuthorityRefused after expiry refresh(), got: {err_exp:#}"
        );

        // Case B2.1: withdraw_correlation refuses substituted target/key payload
        // without mutating victim target watermark.
        let world_w = TestWorld::new()?;
        let beta = world_w.service("beta", Vec::new(), false)?;
        let beta_p = beta.signed_presence(1, |_| {})?;
        world_w.engine(NOW).admit_presence("beta", &beta_p, NOW)?;
        let ws = SingleFileMessagePackBackingStore::new(&world_w.topology_path);
        let snap = ws.pull_all_read_only_snapshot()?;
        let beta_corr = snap
            .iter()
            .find(|e| e.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE)
            .unwrap()
            .clone();
        let fake_alpha_inc = IncarnationRef::new("alpha", digest('1'));
        let mut swapped = snap.clone();
        swapped.push(CultCacheEnvelope {
            key: fake_alpha_inc.key(),
            ..beta_corr
        });
        ensure!(ws.compare_exchange_snapshot(&snap, &swapped)?);
        assert!(
            CultCacheOdinTopologyStore::new(&world_w.topology_path)
                .withdraw_correlation(&fake_alpha_inc)
                .is_err()
        );

        // Case B3.1: decode_publisher_watermark rejects trailing bytes and wrong schema_id.
        let mut wm_trailing = publisher_watermark_envelope("beta", 5, &rfc3339_millis(NOW)?)?;
        wm_trailing.payload.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert!(decode_publisher_watermark("beta", &wm_trailing).is_err());
        let mut wm_schema = publisher_watermark_envelope("beta", 5, &rfc3339_millis(NOW)?)?;
        wm_schema.schema_id = Some("wrong.schema.v99".into());
        assert!(decode_publisher_watermark("beta", &wm_schema).is_err());
        let _ = store;
        Ok(())
    }

    #[test]
    fn soul_s4_presence_deletion_backfill_signed_provenance_and_watermark_isolation() -> Result<()> {
        // E1: deleting ONLY stored presence while signed admitted_activation / correlation remain
        // must fail closed with PresenceAuthorityRefused (both directly and after refresh()).
        let world_e1 = TestWorld::new()?;
        let svc_e1 = world_e1.service("ghostlight", Vec::new(), false)?;
        let inc_e1 = svc_e1.incarnation()?;
        let p5 = svc_e1.signed_presence(5, |_| {})?;
        world_e1.engine(NOW).admit_presence("ghostlight", &p5, NOW)?;
        {
            let s = SingleFileMessagePackBackingStore::new(&world_e1.topology_path);
            let before = s.pull_all_read_only_snapshot()?;
            let after: Vec<_> = before
                .iter()
                .filter(|e| e.r#type != GameCultRuntimePresenceHealthRecord::TYPE)
                .cloned()
                .collect();
            ensure!(s.compare_exchange_snapshot(&before, &after)?);
        }
        let p1 = svc_e1.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 1_000)?;
        let err_e1a = world_e1
            .engine(NOW + 1_000)
            .admit_presence("ghostlight", &p1, NOW + 1_000)
            .unwrap_err();
        assert!(err_e1a.downcast_ref::<PresenceAuthorityRefused>().is_some());
        world_e1.engine(NOW + 2_000).refresh(&inc_e1)?;
        let p1b = svc_e1.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 3_000)?;
        let err_e1b = world_e1
            .engine(NOW + 3_000)
            .admit_presence("ghostlight", &p1b, NOW + 3_000)
            .unwrap_err();
        assert!(err_e1b.downcast_ref::<PresenceAuthorityRefused>().is_some());

        // E3: pre-upgrade store (missing TOPOLOGY_ADMITTED_ACTIVATION_TYPE) backfills signed
        // admitted_activation on refresh() and exact-byte replay so B1.1/B1.2 remain closed.
        let world_e3 = TestWorld::new()?;
        let svc_e3 = world_e3.service("ghostlight", Vec::new(), false)?;
        let inc_e3 = svc_e3.incarnation()?;
        let p5_e3 = svc_e3.signed_presence(5, |_| {})?;
        world_e3.engine(NOW).admit_presence("ghostlight", &p5_e3, NOW)?;
        {
            let s = SingleFileMessagePackBackingStore::new(&world_e3.topology_path);
            let before = s.pull_all_read_only_snapshot()?;
            let after: Vec<_> = before
                .iter()
                .filter(|e| e.r#type != TOPOLOGY_ADMITTED_ACTIVATION_TYPE)
                .cloned()
                .collect();
            ensure!(s.compare_exchange_snapshot(&before, &after)?);
        }
        world_e3.engine(NOW + 60_000).refresh(&inc_e3)?;
        let after_refresh = SingleFileMessagePackBackingStore::new(&world_e3.topology_path)
            .pull_all_read_only_snapshot()?;
        assert!(
            after_refresh
                .iter()
                .any(|e| e.r#type == TOPOLOGY_ADMITTED_ACTIVATION_TYPE),
            "refresh() on pre-upgrade store must backfill signed admitted_activation"
        );

        // E4b: forged TOPOLOGY_ADMITTED_ACTIVATION_TYPE (wrong signature) fails closed with
        // non-PresenceAuthorityRefused error (no fatal Odin crash and no downgrade bypass).
        let world_e4 = TestWorld::new()?;
        let svc_e4 = world_e4.service("ghostlight", Vec::new(), false)?;
        let p5_e4 = svc_e4.signed_presence(5, |_| {})?;
        world_e4.engine(NOW).admit_presence("ghostlight", &p5_e4, NOW)?;
        {
            let s = SingleFileMessagePackBackingStore::new(&world_e4.topology_path);
            let before = s.pull_all_read_only_snapshot()?;
            let mut after = before.clone();
            for env in &mut after {
                if env.r#type == TOPOLOGY_ADMITTED_ACTIVATION_TYPE {
                    let mut dec = decode_admitted_activation_envelope(
                        env,
                        &env.key,
                        &svc_e4.incarnation()?.expected_sha256,
                    )?;
                    dec.activation_sha256 = digest('f');
                    *env = admitted_activation_envelope(
                        &env.key,
                        &svc_e4.incarnation()?.expected_sha256,
                        &dec,
                    )?;
                }
            }
            ensure!(s.compare_exchange_snapshot(&before, &after)?);
        }
        let err_e4 = world_e4
            .engine(NOW + 1_000)
            .admit_presence(
                "ghostlight",
                &svc_e4.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 1_000)?,
                NOW + 1_000,
            )
            .unwrap_err();
        assert!(
            err_e4.downcast_ref::<PresenceAuthorityRefused>().is_none(),
            "forged admitted_activation signature must fail closed without fatal PresenceAuthorityRefused, got: {err_e4:#}"
        );

        // E2: substituted correlation envelope (wrong schema / bad stored_at / key mismatch)
        // must NEVER poison watermark_floor or durable watermarks in withdraw_correlation,
        // reserve_publisher_sequence, or retire_legacy_correlations.
        let world_e2 = TestWorld::new()?;
        let beta = world_e2.service("beta", Vec::new(), false)?;
        let bp = beta.signed_presence(1, |_| {})?;
        world_e2.engine(NOW).admit_presence("beta", &bp, NOW)?;
        let s2 = SingleFileMessagePackBackingStore::new(&world_e2.topology_path);
        let snap2 = s2.pull_all_read_only_snapshot()?;
        let beta_corr = snap2
            .iter()
            .find(|e| e.r#type == OdinRuntimeTopologyCorrelationRecord::TYPE)
            .unwrap()
            .clone();
        let mut poison_rec = decode_correlation(&beta_corr.payload)?;
        poison_rec.publisher_sequence = u64::MAX;
        let poison_bytes = rmp_serde::to_vec(&poison_rec)?;
        let fake_alpha = IncarnationRef::new("alpha", digest('1'));
        let mut poisoned = snap2.clone();
        poisoned.push(CultCacheEnvelope {
            key: fake_alpha.key(),
            r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
            payload: poison_bytes.clone(),
            stored_at: "not-even-rfc3339".into(),
            schema_id: Some("wrong.schema.v99".into()),
        });
        poisoned.push(CultCacheEnvelope {
            key: "rogue-legacy".into(),
            r#type: OdinRuntimeTopologyCorrelationRecord::TYPE.into(),
            payload: poison_bytes,
            stored_at: "not-even-rfc3339".into(),
            schema_id: Some("wrong.schema.v99".into()),
        });
        ensure!(s2.compare_exchange_snapshot(&snap2, &poisoned)?);
        let odin_store = CultCacheOdinTopologyStore::new(&world_e2.topology_path);
        assert!(odin_store.withdraw_correlation(&fake_alpha).is_err());
        odin_store.retire_legacy_correlations()?;
        let next_seq = odin_store.reserve_publisher_sequence("beta", 1)?;
        assert_eq!(
            next_seq, 2,
            "substituted/rogue envelopes must never poison beta watermark floor or disk watermark"
        );

        // E3d: pre-upgrade store (missing admitted_activation) with presence deleted + refresh()
        // MUST backfill signed admitted_activation from Odin-signed correlation so rollback fails.
        let world_e3d = TestWorld::new()?;
        let svc_e3d = world_e3d.service("ghostlight", Vec::new(), false)?;
        let inc_e3d = svc_e3d.incarnation()?;
        let p5_e3d = svc_e3d.signed_presence(5, |_| {})?;
        world_e3d.engine(NOW).admit_presence("ghostlight", &p5_e3d, NOW)?;
        {
            let s = SingleFileMessagePackBackingStore::new(&world_e3d.topology_path);
            let before = s.pull_all_read_only_snapshot()?;
            let after: Vec<_> = before
                .iter()
                .filter(|e| {
                    e.r#type != TOPOLOGY_ADMITTED_ACTIVATION_TYPE
                        && e.r#type != GameCultRuntimePresenceHealthRecord::TYPE
                })
                .cloned()
                .collect();
            ensure!(s.compare_exchange_snapshot(&before, &after)?);
        }
        world_e3d.engine(NOW + 1_000).refresh(&inc_e3d)?;
        let p1_e3d = svc_e3d.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 2_000)?;
        let err_e3d = world_e3d
            .engine(NOW + 2_000)
            .admit_presence("ghostlight", &p1_e3d, NOW + 2_000)
            .unwrap_err();
        assert!(
            err_e3d.downcast_ref::<PresenceAuthorityRefused>().is_some(),
            "E3d: presence deletion + refresh on pre-upgrade store must backfill and refuse rollback, got: {err_e3d:#}"
        );

        // S9-1: live multi-activation rotation where act2 > act1 lexicographically
        // MUST record ALL v2 activations into in-process `admitted_activations`,
        // refusing live rollback under both authority == Some(act2) and authority == None.
        let world_s9 = TestWorld::new()?;
        let svc_a = world_s9.service("ghostlight", Vec::new(), false)?;
        let launch_b = IdunnRuntimeActivationLaunch::issue(
            &svc_a.projection.expected,
            digest('8'),
            NOW - 10,
            &world_s9.idunn_signer,
        )?;
        let act_a = svc_a
            .projection
            .activation
            .as_ref()
            .unwrap()
            .canonical_sha256()?;
        let act_b_rec = launch_b.activation().clone();
        let act_b = act_b_rec.canonical_sha256()?;
        let mut cred_b = Vec::new();
        launch_b.write_credential(&mut cred_b)?;
        let mut proj_b = svc_a.projection.clone();
        proj_b.activation = Some(act_b_rec);
        let signer_b = IdunnRuntimeActivationSigner::from_credential_reader(cred_b.as_slice())?;
        let provider_signer = svc_a.provider_signer;
        let (first_proj, first_signer, second_proj, second_signer) = if act_b > act_a {
            (svc_a.projection, svc_a.activation_signer, proj_b, signer_b)
        } else {
            (proj_b, signer_b, svc_a.projection, svc_a.activation_signer)
        };
        assert!(
            second_proj.activation.as_ref().unwrap().canonical_sha256()?
                > first_proj.activation.as_ref().unwrap().canonical_sha256()?
        );
        world_s9.publish_projection(&first_proj)?;
        let live_engine = world_s9.engine(NOW);
        let first_svc = TestService {
            projection: first_proj,
            provider_signer,
            activation_signer: first_signer,
        };
        let p5_first = first_svc.signed_presence(5, |_| {})?;
        live_engine.admit_presence("ghostlight", &p5_first, NOW)?;
        let saved_first_snap = SingleFileMessagePackBackingStore::new(&world_s9.topology_path)
            .pull_all_read_only_snapshot()?;
        // Switch authority to second_svc (act2 > act1) and admit seq 5.
        world_s9.publish_projection(&second_proj)?;
        let second_svc = TestService {
            projection: second_proj,
            provider_signer: first_svc.provider_signer,
            activation_signer: second_signer,
        };
        let p5_second =
            second_svc.signed_presence(5, |r| r.observed_at_unix_millis = NOW + 1_000)?;
        live_engine.admit_presence("ghostlight", &p5_second, NOW + 1_000)?;
        // Replay saved_first_snap (without presence) so disk only has v1 {act1}.
        {
            let s = SingleFileMessagePackBackingStore::new(&world_s9.topology_path);
            let cur = s.pull_all_read_only_snapshot()?;
            let replayed: Vec<_> = saved_first_snap
                .iter()
                .filter(|e| e.r#type != GameCultRuntimePresenceHealthRecord::TYPE)
                .cloned()
                .collect();
            ensure!(s.compare_exchange_snapshot(&cur, &replayed)?);
        }
        let p1_second =
            second_svc.signed_presence(1, |r| r.observed_at_unix_millis = NOW + 2_000)?;
        let err_s9 = live_engine
            .admit_presence("ghostlight", &p1_second, NOW + 2_000)
            .unwrap_err();
        assert!(
            err_s9.downcast_ref::<PresenceAuthorityRefused>().is_some(),
            "S9-1: live engine must record all v2 activations in RAM (including act2 > act1), got: {err_s9:#}"
        );
        Ok(())
    }

    #[test]
    fn verify_public_presence_enforces_write_lease_and_backward_clock_refreshes_correlation()
    -> Result<()> {
        // B-R7-1: verify_public_presence must reject fenced/revoked-lease active presences
        // and mismatched projected leases, while allowing legitimate warming presences and
        // computing lease_bound from classify_current_lease.
        let world = TestWorld::new()?;
        let svc = world.service("ghostlight", Vec::new(), true)?;
        let lease_sha = svc
            .projection
            .current_lease
            .as_ref()
            .unwrap()
            .canonical_sha256()?;
        let active_bytes = svc.signed_presence(1, |r| {
            r.state = "active".into();
            r.write_lease_sha256 = Some(lease_sha.clone());
        })?;
        let active_rec = decode_presence(&active_bytes)?;
        let env = CultCacheEnvelope {
            key: presence_store_key(
                &IncarnationRef::new(
                    "ghostlight",
                    svc.projection.expected.canonical_sha256()?,
                ),
                &active_rec.signer_identity_id,
            ),
            r#type: GameCultRuntimePresenceHealthRecord::TYPE.into(),
            payload: active_bytes,
            stored_at: rfc3339_millis(NOW)?,
            schema_id: Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
        };
        let engine = world.engine(NOW);
        let (_, bound) = engine
            .verify_public_presence(&env, &svc.projection, NOW)?
            .expect("valid lease-bound active presence must verify");
        assert!(bound, "bound active presence must report lease_bound = true");

        // Fenced incumbent (current_lease withdrawn -> None): must NOT be served!
        let mut fenced_proj = svc.projection.clone();
        fenced_proj.current_lease = None;
        assert!(
            engine
                .verify_public_presence(&env, &fenced_proj, NOW)?
                .is_none(),
            "B-R7-1: fenced active presence with revoked write lease must be excluded"
        );

        // Mismatched projected lease (fails lease_binds): must NOT be served!
        let mut bad_lease_proj = svc.projection.clone();
        bad_lease_proj
            .current_lease
            .as_mut()
            .unwrap()
            .expected_projection_sha256 = digest('f');
        let bad_lease_sha = bad_lease_proj
            .current_lease
            .as_ref()
            .unwrap()
            .canonical_sha256()?;
        let bad_active_bytes = svc.signed_presence(2, |r| {
            r.state = "active".into();
            r.write_lease_sha256 = Some(bad_lease_sha);
        })?;
        let bad_env = CultCacheEnvelope {
            payload: bad_active_bytes,
            ..env.clone()
        };
        assert!(
            engine
                .verify_public_presence(&bad_env, &bad_lease_proj, NOW)?
                .is_none(),
            "B-R7-1: unbound mismatched projected lease must be excluded"
        );

        // Legitimate warming presence with write_lease_sha256 = None still verifies (lease_bound = false).
        let warming_bytes = svc.signed_presence(3, |r| {
            r.state = "warming".into();
            r.write_lease_sha256 = None;
        })?;
        let warming_env = CultCacheEnvelope {
            payload: warming_bytes,
            ..env
        };
        let (warming_rec, warming_bound) = engine
            .verify_public_presence(&warming_env, &fenced_proj, NOW)?
            .expect("legitimate warming presence without lease must still verify");
        assert_eq!(warming_rec.state, "warming");
        assert!(!warming_bound);

        // B-R7-2: backward clock step must trigger refresh_due and rewrite observed_at_unix_millis
        // to `now` instead of leaving a future-dated correlation unrefreshed.
        let world_clk = TestWorld::new()?;
        let prov = world_clk.service("ghostlight", Vec::new(), false)?;
        let prov_inc = IncarnationRef::new(
            "ghostlight",
            prov.projection.expected.canonical_sha256()?,
        );
        let p1 = prov.signed_presence(1, |r| r.observed_at_unix_millis = NOW)?;
        // Reject future received_at (> now + skew).
        assert!(
            world_clk
                .engine(NOW)
                .admit_presence("ghostlight", &p1, NOW + 20_000)
                .is_err(),
            "admit_presence must reject future trusted_received_at_unix_millis"
        );
        // Admit when clock was 20s ahead (still within 30s presence_maximum_age_millis).
        world_clk
            .engine(NOW + 20_000)
            .admit_presence("ghostlight", &p1, NOW + 20_000)?;
        // Step clock backward by 15s to NOW + 5_000; refresh must rewrite observed_at to NOW + 5_000.
        let refreshed_bytes = world_clk
            .engine(NOW + 5_000)
            .refresh(&prov_inc)?
            .expect("correlation must be present");
        let refreshed = decode_correlation(&refreshed_bytes)?;
        assert_eq!(
            refreshed.observed_at_unix_millis,
            NOW + 5_000,
            "B-R7-2: backward clock step must refresh future-dated correlation"
        );
        Ok(())
    }
}
