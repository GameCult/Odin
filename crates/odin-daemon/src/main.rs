use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::net::{SocketAddr, UdpSocket};
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use cultcache_rs::{
    CultCacheEnvelope, CultCacheExpectedEnvelope, DatabaseEntry, SingleFileMessagePackBackingStore,
};
use cultmesh_rs::{
    CultMeshRudpDocumentServer, CultMeshRudpDocumentServerOptions, CultMeshRudpPollOutcome,
    CultMeshRudpRawDocumentReceipt, CultMeshRudpRawDocumentSink, CultMeshRudpSnapshotQuery,
    CultMeshRudpSnapshotSource, CultMeshSystemClock,
};
use cultnet_rs::{
    CultNetRawDocumentRecord, CultNetRawPayloadEncoding, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA,
    GameCultProviderHealthIdentity, GameCultRuntimeCapability,
    GameCultRuntimePresenceHealthPurpose, GameCultRuntimePresenceHealthRecord,
    IDUNN_EXPECTED_INCARNATION_SCHEMA, IDUNN_PROCESS_WRITE_LEASE_SCHEMA,
    IDUNN_RUNTIME_ACTIVATION_CREDENTIAL_NAME, IDUNN_RUNTIME_ACTIVATION_SCHEMA,
    IdunnExpectedIncarnationRecord, IdunnProcessWriteLeaseRecord, IdunnRuntimeActivationRecord,
    IdunnRuntimeActivationSigner, IdunnServiceIdentity,
    OdinRuntimeTopologyCorrelationRecord, OdinTopologyIdentity, ServiceIdentityProfile,
    ServiceIdentitySignature, ServiceIdentitySigner, ServiceIdentityTrustAnchor,
    derive_service_identity_id, open_service_identity_credential_reader, verify_runtime_authority,
    verify_service_identity_signature_with_public_key,
};
use fs2::FileExt;
use odin_daemon::{
    AuthenticationPolicy, CultCacheIdunnProjectionSource, CultCacheOdinTopologyStore,
    IdunnProjectionSource, IncarnationRef, OdinTopologyAuthority, PresenceAuthorityRefused,
    ProjectionLookup, ProjectionUnreadable, SystemClock, decode_presence,
    read_regular_file_snapshot,
};

const TARGET: &str = "odin";
const HEALTH_CONTRACT: &str = "odin.runtime-health.v1";
const RENDEZVOUS_CAPABILITY: &str = "odin.verse-rendezvous";
const RENDEZVOUS_SCHEMA: &str = "odin.verse-topology.v1";
const RENDEZVOUS_COMPATIBILITY: &str = "v1";
const STATE_SCHEMA_GENERATION: &str = "odin-v2";
// rmp-serde SHA-256 of deployment/idunn/recipe.toml's exact [state] value.
const STATE_CONTRACT_SHA256: &str =
    "sha256-4f2f2dcd931d16f6b02bf295f41227b867aa982765661d55fa9f29fb2db7e449";

const RUNTIME_BUNDLE_ENVIRONMENT: &str = "GAMECULT_IDUNN_RUNTIME_BUNDLE";
const CANDIDATE_BIND_ENVIRONMENT: &str = "GAMECULT_IDUNN_CANDIDATE_BIND";
const PROCESS_WRITE_LEASE_ENVIRONMENT: &str = "GAMECULT_IDUNN_PROCESS_WRITE_LEASE";
const TOPOLOGY_IDENTITY_ENVIRONMENT: &str = "ODIN_TOPOLOGY_IDENTITY";
const SYSTEMD_LISTEN_PID_ENVIRONMENT: &str = "LISTEN_PID";
const SYSTEMD_LISTEN_FDS_ENVIRONMENT: &str = "LISTEN_FDS";
const SYSTEMD_LISTEN_FDNAMES_ENVIRONMENT: &str = "LISTEN_FDNAMES";
const ACTIVATION_SIGNER_FD_NAME: &str = IDUNN_RUNTIME_ACTIVATION_CREDENTIAL_NAME;
const PROVIDER_SIGNER_FD_NAME: &str = "gamecult-runtime-presence-identity";
#[cfg(unix)]
const SYSTEMD_LISTEN_FDS_START: RawFd = 3;

// Long enough for Idunn to warm, fence the incumbent, and grant the lease. A
// candidate that never hears back is cleaned up by Idunn's own abort; this
// only bounds how long it sits idle first.
const BOOTSTRAP_LEASE_TIMEOUT: Duration = Duration::from_secs(300);
// How long the UDP socket may fail every poll before that is a dead socket
// rather than a hiccup. Odin then ends and Idunn restarts it.
const POLL_FAILURE_LIMIT: Duration = Duration::from_secs(30);
const POLL_FAILURE_BACKOFF: Duration = Duration::from_millis(100);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const PROJECTION_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(2);
const MAX_RECENT_WARMING_PROOFS: usize = 64;
// Match BOOTSTRAP_LEASE_TIMEOUT (300s) so an incumbent fencing window (up to
// 90s before SIGKILL) never expires the candidate's Warming proof before Idunn
// grants its write lease.
const WARMING_PROOF_LIFETIME_MILLIS: u64 = 300_000;
const CAS_ATTEMPTS: usize = 8;
const MAX_SCHEMA_ID_BYTES: usize = 256;
const MAX_RECORD_KEY_BYTES: usize = 512;
const MAX_MESSAGE_ID_BYTES: usize = 128;
const MAX_FILTER_VALUES: usize = 64;

type TopologyAuthority = OdinTopologyAuthority<
    CultCacheIdunnProjectionSource,
    CultCacheOdinTopologyStore,
    ServiceIdentitySigner<OdinTopologyIdentity>,
    SystemClock,
>;

/// Relative path of Odin's durable store inside the state root. The recipe's
/// `topology` state slot in `deployment/idunn/recipe.toml` is the authority for
/// this name; Idunn owns where the root itself lives and hardens it, so the
/// daemon is told the root and never the file.
const TOPOLOGY_SLOT: &str = "topology.cc";

#[derive(Clone, Debug)]
struct Options {
    store: PathBuf,
    idunn_projection: PathBuf,
    idunn_anchor: PathBuf,
}

struct RuntimeAuthority {
    expected: IdunnExpectedIncarnationRecord,
    expected_sha256: String,
    activation: IdunnRuntimeActivationRecord,
    activation_sha256: String,
    activation_signer: IdunnRuntimeActivationSigner,
    provider_signer: ServiceIdentitySigner<GameCultProviderHealthIdentity>,
}

struct ProcessWriteLeaseGuard {
    _lock: File,
    record: IdunnProcessWriteLeaseRecord,
    sha256: String,
}

struct RuntimeState {
    options: Options,
    candidate: SocketAddr,
    authority_material: RuntimeAuthority,
    idunn_anchor: Option<ServiceIdentityTrustAnchor>,
    topology_signer: Option<ServiceIdentitySigner<OdinTopologyIdentity>>,
    topology: Option<TopologyAuthority>,
    write_lease: Option<ProcessWriteLeaseGuard>,
    write_lease_path: PathBuf,
    write_lease_lost: RefCell<Option<String>>,
    recent_warming_proofs: VecDeque<(String, u64)>,
    publisher_sequence: u64,
    log_gate: RefCell<LogGate>,
}

#[derive(Clone)]
struct SinkHandle(Rc<RefCell<RuntimeState>>);

#[derive(Clone)]
struct SnapshotHandle(Rc<RefCell<RuntimeState>>);

impl CultMeshRudpRawDocumentSink for SinkHandle {
    fn accept_raw_document(&mut self, receipt: CultMeshRudpRawDocumentReceipt) -> Result<()> {
        self.0.borrow_mut().accept_raw_document(receipt)
    }
}

impl CultMeshRudpSnapshotSource for SnapshotHandle {
    fn raw_snapshot(
        &mut self,
        query: &CultMeshRudpSnapshotQuery,
    ) -> Result<Vec<CultNetRawDocumentRecord>> {
        self.0.borrow_mut().raw_snapshot(query)
    }
}

impl RuntimeState {
    fn open(
        options: Options,
        candidate: SocketAddr,
        signer_descriptors: (File, File),
    ) -> Result<Self> {
        let authority_material = load_runtime_authority(
            Path::new(&required_environment(RUNTIME_BUNDLE_ENVIRONMENT)?),
            signer_descriptors,
        )?;
        require_expected_contract(&authority_material.expected, candidate)?;

        let idunn_anchor = read_trust_anchor::<IdunnServiceIdentity>(&options.idunn_anchor)?;
        let projection_source = CultCacheIdunnProjectionSource::new(&options.idunn_projection);
        // This process is one exact incarnation, named by the Expected digest
        // in its immutable runtime bundle. The projection may carry other
        // incarnations of `odin` at the same time -- the one being replaced,
        // or the candidate replacing this one -- and none of them is this
        // process's business here. Only its own incarnation is looked up.
        //
        // The projected activation is deliberately not compared. Idunn
        // publishes an activation only after it has observed the process that
        // owns it, so at this moment the projection has none for this launch
        // yet. The bundle's own activation is verified against the Idunn anchor
        // below, and the write lease -- the thing that actually authorises
        // writing state -- is checked against the live projection before Odin
        // writes anything.
        let projection = projection_source
            .projection(&self_incarnation(&authority_material))?
            .context("Idunn projection has no Expected for this Odin incarnation")?;
        let provider_anchor = projection
            .provider_anchor
            .as_ref()
            .context("Idunn projection has no Odin runtime-presence trust anchor")?;
        ensure!(
            provider_anchor.signer_identity_id
                == authority_material.provider_signer.entry().identity_id
                && provider_anchor.signer_public_key
                    == authority_material.provider_signer.entry().public_key,
            "Odin provider signer differs from Idunn's projected trust anchor"
        );
        verify_runtime_authority(
            &authority_material.expected,
            &authority_material.activation,
            &idunn_anchor,
            &provider_anchor.signer_public_key,
        )?;

        let topology_identity_path =
            PathBuf::from(required_environment(TOPOLOGY_IDENTITY_ENVIRONMENT)?);
        let topology_signer = open_service_identity_credential_reader::<OdinTopologyIdentity>(
            File::open(&topology_identity_path).with_context(|| {
                format!(
                    "opening Odin topology identity credential {}",
                    topology_identity_path.display()
                )
            })?,
        )?;
        let store_sequence = prior_self_publisher_sequence(
            &options.store,
            authority_material
                .provider_signer
                .entry()
                .identity_id
                .as_str(),
            &authority_material.provider_signer.entry().public_key,
        )?;

        Ok(Self {
            options,
            candidate,
            authority_material,
            idunn_anchor: Some(idunn_anchor),
            topology_signer: Some(topology_signer),
            topology: None,
            write_lease: None,
            write_lease_path: PathBuf::from(required_environment(PROCESS_WRITE_LEASE_ENVIRONMENT)?),
            write_lease_lost: RefCell::new(None),
            recent_warming_proofs: VecDeque::new(),
            publisher_sequence: store_sequence,
            log_gate: RefCell::default(),
        })
    }

    fn activated(&self) -> bool {
        self.topology.is_some() && self.write_lease.is_some()
    }

    fn try_activate(&mut self) -> Result<bool> {
        if self.activated() {
            return Ok(true);
        }
        let Some(lease) = acquire_process_write_lease(
            &self.write_lease_path,
            &self.authority_material,
            &self.recent_warming_proofs,
        )?
        else {
            return Ok(false);
        };
        let Some(projected) = CultCacheIdunnProjectionSource::new(&self.options.idunn_projection)
            .projection(&self_incarnation(&self.authority_material))?
        else {
            return Ok(false);
        };
        if projected.current_lease.as_ref() != Some(&lease.record) {
            return Ok(false);
        }
        let signer = self
            .topology_signer
            .take()
            .context("Odin topology signer was already consumed")?;
        let idunn_anchor = self
            .idunn_anchor
            .take()
            .context("Idunn trust anchor was already consumed")?;
        self.write_lease = Some(lease);
        self.topology = Some(OdinTopologyAuthority::new(
            CultCacheIdunnProjectionSource::new(&self.options.idunn_projection),
            CultCacheOdinTopologyStore::new(&self.options.store),
            signer,
            SystemClock,
            idunn_anchor,
            AuthenticationPolicy::default(),
        ));
        Ok(true)
    }

    fn accept_raw_document(&mut self, receipt: CultMeshRudpRawDocumentReceipt) -> Result<()> {
        ensure!(
            self.activated(),
            "Odin does not admit or persist provider documents before its process-write lease"
        );
        self.require_current_write_lease()?;
        validate_raw_document_shape(&receipt.document)?;
        if receipt.document.schema_id == GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA {
            return self
                .admit_presence_document(&receipt.document, receipt.received_at_unix_millis);
        }
        persist_generic_document(&self.options.store, &receipt.document)
    }

    fn retire_legacy_correlations(&self) -> Result<usize> {
        self.require_current_write_lease()?;
        self.topology
            .as_ref()
            .context("Odin topology authority is absent")?
            .store()
            .retire_legacy_correlations()
    }

    /// The one admission path for a runtime-presence document, whether a
    /// provider delivered it over RUDP or Odin signed it for itself.
    fn admit_presence_document(
        &self,
        document: &CultNetRawDocumentRecord,
        received_at_unix_millis: u64,
    ) -> Result<()> {
        let presence = decode_presence(&document.payload)?;
        ensure!(
            document.record_key == presence.target,
            "runtime-presence document key differs from its signed target"
        );
        self.topology
            .as_ref()
            .context("Odin topology authority is absent")?
            .admit_presence(&presence.target, &document.payload, received_at_unix_millis)?;
        Ok(())
    }

    fn raw_snapshot(
        &mut self,
        query: &CultMeshRudpSnapshotQuery,
    ) -> Result<Vec<CultNetRawDocumentRecord>> {
        validate_snapshot_filters(query)?;
        if exact_self_presence_query(query) {
            let (state, detail) = if self.activated() {
                self.require_current_write_lease()?;
                ("active", format!("route-observation:{}", query.message_id))
            } else {
                ("warming", format!("idunn-warming:{}", query.message_id))
            };
            return Ok(vec![self.signed_presence_document(state, &detail)?]);
        }
        ensure!(
            self.activated(),
            "Odin catalog is unavailable until Idunn grants its process-write lease"
        );
        self.require_current_write_lease()?;
        self.stored_snapshot(query)
    }

    fn signed_presence_document(
        &mut self,
        state: &str,
        detail: &str,
    ) -> Result<CultNetRawDocumentRecord> {
        let now = unix_millis()?;
        self.publisher_sequence = self
            .publisher_sequence
            .checked_add(1)
            .context("Odin runtime-presence publisher sequence exhausted")?;
        let expected = &self.authority_material.expected;
        let activation = &self.authority_material.activation;
        let source_runtime_id = expected.runtime_id.clone();
        let mut record = GameCultRuntimePresenceHealthRecord {
            schema_version: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
            target: expected.target.clone(),
            expected_projection_sha256: self.authority_material.expected_sha256.clone(),
            plan_id: expected.plan_id.clone(),
            incarnation_id: expected.incarnation_id.clone(),
            sealed_release_id: expected.sealed_release_id.clone(),
            activation_witness_sha256: self.authority_material.activation_sha256.clone(),
            state_schema_generation: expected.state_schema_generation.clone(),
            state_contract_sha256: expected.state_contract_sha256.clone(),
            runtime_id: expected.runtime_id.clone(),
            runtime_instance_id: activation.runtime_instance_id.clone(),
            bound_endpoint: Some(format!("rudp://{}", self.candidate)),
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
            state: state.into(),
            detail: detail.into(),
            write_lease_sha256: self.write_lease.as_ref().map(|lease| lease.sha256.clone()),
            signer_identity_id: self
                .authority_material
                .provider_signer
                .entry()
                .identity_id
                .clone(),
            publisher_sequence: self.publisher_sequence,
            observed_at_unix_millis: now,
            signature_algorithm: "ed25519".into(),
            signature: Vec::new(),
            activation_signer_identity_id: activation.activation_signer_identity_id.clone(),
            activation_signature: Vec::new(),
        };
        ensure!(
            (state == "warming" && record.write_lease_sha256.is_none())
                || (state == "active" && record.write_lease_sha256.is_some()),
            "Odin presence state does not match its process-write authority"
        );
        let proof_payload = record.canonical_proof_payload()?;
        record.signature = self
            .authority_material
            .provider_signer
            .sign::<GameCultRuntimePresenceHealthPurpose>(&proof_payload)
            .signature;
        record.activation_signature = self
            .authority_material
            .activation_signer
            .sign_presence_proof(&record)?;
        record.validate()?;
        let payload = rmp_serde::to_vec(&record)?;
        ensure!(
            decode_presence(&payload)? == record,
            "Odin runtime presence is not canonical MessagePack"
        );
        if state == "warming" {
            remember_recent_warming_proof(
                &mut self.recent_warming_proofs,
                record.canonical_sha256()?,
                now,
            );
        }
        Ok(CultNetRawDocumentRecord {
            schema_id: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
            record_key: TARGET.into(),
            stored_at: rfc3339_millis(now)?,
            payload_encoding: CultNetRawPayloadEncoding::Messagepack,
            payload,
            source_runtime_id: Some(source_runtime_id),
            source_agent_id: Some(record.signer_identity_id),
            source_role: Some("runtime-presence-health-publisher".into()),
            tags: Some(vec!["cultnet.transport.rudp.v0".into()]),
        })
    }

    /// Odin is the store, so its own heartbeat is admitted into the store
    /// directly. It never crosses RUDP to itself, and so never takes one of the
    /// server's bounded session slots from the providers it serves: a table
    /// full of lingering publisher sessions cannot make Odin miss its own
    /// liveness.
    fn publish_self_presence(&mut self, detail: &str) -> Result<()> {
        self.require_current_write_lease()?;
        self.require_own_projection()?;
        let document = self.signed_presence_document("active", detail)?;
        self.admit_presence_document(&document, unix_millis()?)
    }

    /// Idunn's projection of this process's own incarnation. A failure to
    /// establish it that is not a failed file read -- undecodable, ambiguous,
    /// substituted, or with no Expected for this incarnation -- is a failure of
    /// Odin's own authority, so it is marked for the temporary fatal rule in
    /// `survive`. A failed file read is not (see `own_projection_failure`), nor
    /// are failures about other incarnations: they are read, logged and skipped
    /// where they are met.
    fn require_own_projection(&self) -> Result<()> {
        let path = &self.options.idunn_projection;
        match CultCacheIdunnProjectionSource::new(path)
            .lookup_projection(&self_incarnation(&self.authority_material))
        {
            Err(error) => Err(own_projection_failure(error)),
            // No file is an I/O condition (Idunn replaces it atomically, so it
            // is briefly or wrongly unreadable), not a projection that
            // disowns Odin. Decided from the single snapshot read so a
            // transient disappearance/reappearance cannot race into a false
            // refusal.
            Ok(ProjectionLookup::FileAbsent) => Err(anyhow::Error::new(std::io::Error::from(
                std::io::ErrorKind::NotFound,
            ))
            .context(format!("Idunn's projection {} is absent", path.display()))
            .context(ProjectionUnreadable)),
            Ok(ProjectionLookup::IncarnationAbsent) => Err(PresenceAuthorityRefused(
                "Idunn projects no Expected for Odin's own incarnation",
            )
            .into()),
            Ok(ProjectionLookup::Present(_)) => Ok(()),
        }
    }

    fn latch_write_lease_lost(&self, reason: String) -> anyhow::Error {
        let mut slot = self.write_lease_lost.borrow_mut();
        let stored = slot.get_or_insert(reason).clone();
        WriteLeaseLost(stored).into()
    }

    fn check_write_lease_lost(&self) -> Result<()> {
        if let Some(reason) = self.write_lease_lost.borrow().as_ref() {
            return Err(WriteLeaseLost(reason.clone()).into());
        }
        Ok(())
    }

    fn require_current_write_lease(&self) -> Result<()> {
        self.check_write_lease_lost()?;
        let held = self
            .write_lease
            .as_ref()
            .context("Odin has no process-write lease")?;
        // A lease Odin cannot read is a lease Odin cannot show it still holds.
        let current = match read_process_write_lease(&self.write_lease_path) {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                return Err(
                    self.latch_write_lease_lost("Odin process-write lease was withdrawn".into()),
                );
            }
            Err(error) => {
                return Err(self.latch_write_lease_lost(format!(
                    "Odin process-write lease is unreadable: {error:#}"
                )));
            }
        };
        if current != held.record || current.canonical_sha256()? != held.sha256 {
            return Err(self.latch_write_lease_lost(
                "Odin process-write lease changed after admission".into(),
            ));
        }
        Ok(())
    }

    fn refresh_all_correlations(&mut self) -> Result<()> {
        self.require_current_write_lease()?;
        let topology = self
            .topology
            .as_ref()
            .context("Odin topology authority is absent")?;
        let mut incarnations = incarnation_keys(
            &self.options.idunn_projection,
            IdunnExpectedIncarnationRecord::TYPE,
        )?;
        incarnations.extend(incarnation_keys(
            &self.options.store,
            OdinRuntimeTopologyCorrelationRecord::TYPE,
        )?);
        // Each incarnation is refreshed on its own: one whose records cannot be
        // read is that incarnation's failure, and never stops the others.
        for incarnation in incarnations {
            if let Err(error) = topology.refresh(&incarnation) {
                self.log_repeating(
                    &format!("refresh of incarnation {}", incarnation.key()),
                    format!("failed; the rest are unaffected: {error:#}"),
                );
            }
        }
        Ok(())
    }

    /// The catalog serves what is stored, one record at a time: a record that
    /// does not decode, or whose projection cannot be read, is skipped and
    /// logged, and is never a reason to refuse every other record. Odin's
    /// correlations are not part of the catalog: Idunn reads them from the
    /// store file, and a target has one per incarnation, so keying them by
    /// target would collide for the whole deploy window.
    fn stored_snapshot(
        &self,
        query: &CultMeshRudpSnapshotQuery,
    ) -> Result<Vec<CultNetRawDocumentRecord>> {
        let entries = read_regular_file_snapshot(&self.options.store)?.unwrap_or_default();
        let projections = CultCacheIdunnProjectionSource::new(&self.options.idunn_projection);
        let mut seen_envelopes: BTreeSet<(String, String)> = BTreeSet::new();
        let mut selected: BTreeMap<(String, String), (CultNetRawDocumentRecord, Option<PresenceRank>)> =
            BTreeMap::new();
        for envelope in &entries {
            let (document, rank) = match self.public_document(&projections, envelope) {
                Ok(Some(pair)) => pair,
                Ok(None) => continue,
                Err(error) => {
                    self.log_repeating(
                        &format!("catalog skips {} {}", envelope.r#type, envelope.key),
                        format!("{error:#}"),
                    );
                    continue;
                }
            };
            if !query_allows(query, &document) {
                continue;
            }
            ensure!(
                seen_envelopes.insert((envelope.r#type.clone(), envelope.key.clone())),
                "Odin catalog contains duplicate stored envelopes for ({}, {})",
                envelope.r#type,
                envelope.key
            );
            let identity = (document.schema_id.clone(), document.record_key.clone());
            match selected.get(&identity) {
                None => {
                    selected.insert(identity, (document, rank));
                }
                Some((_, Some(existing_rank))) if rank.is_some() => {
                    let candidate_rank = rank.as_ref().unwrap();
                    if candidate_rank > existing_rank {
                        selected.insert(identity, (document, rank));
                    }
                }
                Some(_) => {
                    bail!("Odin catalog contains duplicate public document identities");
                }
            }
        }
        Ok(selected.into_values().map(|(doc, _)| doc).collect())
    }

    /// One stored record as the Verse sees it; `None` when it is not public.
    fn public_document(
        &self,
        projections: &CultCacheIdunnProjectionSource,
        envelope: &CultCacheEnvelope,
    ) -> Result<Option<(CultNetRawDocumentRecord, Option<PresenceRank>)>> {
        let Some(schema_id) = envelope.schema_id.clone() else {
            return Ok(None);
        };
        if envelope.r#type != GameCultRuntimePresenceHealthRecord::TYPE {
            let schema_matches_type =
                document_type_for_schema(&schema_id).ok().as_deref() == Some(envelope.r#type.as_str());
            return Ok((schema_matches_type && is_peer_document_type(&envelope.r#type)).then(|| {
                (
                    CultNetRawDocumentRecord {
                        schema_id,
                        record_key: envelope.key.clone(),
                        stored_at: envelope.stored_at.clone(),
                        payload_encoding: CultNetRawPayloadEncoding::Messagepack,
                        payload: envelope.payload.clone(),
                        source_runtime_id: None,
                        source_agent_id: None,
                        source_role: None,
                        tags: None,
                    },
                    None,
                )
            }));
        }
        let topology = self
            .topology
            .as_ref()
            .context("Odin topology authority is absent")?;
        let presence_hint = decode_presence(&envelope.payload)?;
        let Some(projection) = projections.projection(&IncarnationRef::new(
            presence_hint.target.clone(),
            presence_hint.expected_projection_sha256.clone(),
        ))?
        else {
            return Ok(None);
        };
        let now = unix_millis()?;
        let Some((presence, lease_bound)) =
            topology.verify_public_presence(envelope, &projection, now)?
        else {
            return Ok(None);
        };
        let rank = PresenceRank {
            lease_bound,
            is_active: presence.state == "active",
            observed_at_ms: presence.observed_at_unix_millis,
            publisher_sequence: presence.publisher_sequence,
            incarnation_key: envelope.key.clone(),
        };
        Ok(Some((
            CultNetRawDocumentRecord {
                schema_id,
                record_key: presence.target.clone(),
                stored_at: envelope.stored_at.clone(),
                payload_encoding: CultNetRawPayloadEncoding::Messagepack,
                payload: envelope.payload.clone(),
                source_runtime_id: Some(presence.runtime_id),
                source_agent_id: Some(presence.signer_identity_id),
                source_role: Some("runtime-presence-health-publisher".into()),
                tags: Some(vec!["odin-observed".into()]),
            },
            Some(rank),
        )))
    }

    /// Log a line that a persistent fault would otherwise repeat on every pass:
    /// once per subject per minute, or as soon as its message changes.
    fn log_repeating(&self, subject: &str, message: String) {
        self.log_gate
            .borrow_mut()
            .emit(subject, &message, Instant::now());
    }
}

/// A failure to read Odin's own projection. Only a failure of the file read
/// itself (marked `ProjectionUnreadable` where the file is read: permission
/// denied, not found, interrupted) says nothing about what Idunn published and
/// is retried. Anything the reader decoded or validated and did not accept is a
/// failure of Odin's own authority, marked for the fatal rule in `survive`,
/// whatever error it wraps.
fn own_projection_failure(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<ProjectionUnreadable>().is_some() {
        return error;
    }
    error.context(PresenceAuthorityRefused(
        "Odin's own projected authority cannot be read",
    ))
}

/// Once-per-interval admission for repeating log lines, keyed by subject.
#[derive(Default)]
struct LogGate {
    seen: BTreeMap<String, LoggedLine>,
    suppressed_total: u64,
}

struct LoggedLine {
    at: Instant,
    message: String,
    suppressed: u64,
}

const REPEATED_LOG_INTERVAL: Duration = Duration::from_secs(60);
const MAX_LOG_SUBJECTS: usize = 1024;

impl LogGate {
    fn emit(&mut self, subject: &str, message: &str, now: Instant) {
        if let Some(repeats) = self.admit(subject, message, now) {
            if repeats == 0 {
                eprintln!("Odin {subject}: {message}");
            } else {
                eprintln!("Odin {subject}: {message} ({repeats} repeats suppressed)");
            }
        }
    }

    fn emit_per_subject(&mut self, subject: &str, message: &str, now: Instant) {
        if let Some(repeats) = self.admit_per_subject(subject, message, now) {
            if repeats == 0 {
                eprintln!("Odin {subject}: {message}");
            } else {
                eprintln!("Odin {subject}: {message} ({repeats} repeats suppressed)");
            }
        }
    }

    /// `Some(repeats suppressed since the last line)` when the line is to be
    /// written, `None` when it repeats one written less than the interval ago.
    fn admit(&mut self, subject: &str, message: &str, now: Instant) -> Option<u64> {
        if let Some(line) = self.seen.get_mut(subject)
            && line.message == message
            && now.saturating_duration_since(line.at) < REPEATED_LOG_INTERVAL
        {
            line.suppressed += 1;
            self.suppressed_total += 1;
            return None;
        }
        self.record(subject, message, now)
    }

    /// Rate-limits strictly per `subject` regardless of changing `message`
    /// text (prevents attacker-controlled rejection reasons from bypassing
    /// suppression).
    fn admit_per_subject(&mut self, subject: &str, message: &str, now: Instant) -> Option<u64> {
        if let Some(line) = self.seen.get_mut(subject)
            && now.saturating_duration_since(line.at) < REPEATED_LOG_INTERVAL
        {
            line.suppressed += 1;
            self.suppressed_total += 1;
            return None;
        }
        self.record(subject, message, now)
    }

    fn record(&mut self, subject: &str, message: &str, now: Instant) -> Option<u64> {
        let repeats = self.seen.remove(subject).map_or(0, |line| line.suppressed);
        if self.seen.len() >= MAX_LOG_SUBJECTS {
            self.seen
                .retain(|_, line| now.saturating_duration_since(line.at) < REPEATED_LOG_INTERVAL);
            if self.seen.len() >= MAX_LOG_SUBJECTS {
                self.seen.clear();
            }
        }
        self.seen.insert(
            subject.to_owned(),
            LoggedLine {
                at: now,
                message: message.to_owned(),
                suppressed: 0,
            },
        );
        Some(repeats)
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: odin-daemon --state-root <PATH> --idunn-projection <PATH> --idunn-anchor <PATH>\n\
             Env: GAMECULT_IDUNN_RUNTIME_BUNDLE, GAMECULT_IDUNN_CANDIDATE_BIND, \
             GAMECULT_IDUNN_PROCESS_WRITE_LEASE, ODIN_TOPOLOGY_IDENTITY, \
             LISTEN_PID, LISTEN_FDS, LISTEN_FDNAMES"
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("odin-daemon {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Capture inherited systemd signer FDs 3 and 4 FIRST, before binding any
    // socket or opening any file, so no FD allocation in this process can ever
    // alias FD 3 or FD 4.
    let signer_descriptors = take_runtime_signer_descriptors()?;
    let options = parse_options(args.into_iter())?;
    let candidate: SocketAddr = required_environment(CANDIDATE_BIND_ENVIRONMENT)?
        .parse()
        .context("parsing Idunn candidate bind")?;
    ensure!(
        candidate.ip().is_loopback() && candidate.port() != 0,
        "Odin candidate bind must be one fixed loopback socket"
    );
    let socket = UdpSocket::bind(candidate)
        .with_context(|| format!("binding Odin CultNet RUDP candidate {candidate}"))?;
    let state = Rc::new(RefCell::new(RuntimeState::open(
        options,
        candidate,
        signer_descriptors,
    )?));
    let mut server = CultMeshRudpDocumentServer::new(
        socket,
        SinkHandle(state.clone()),
        SnapshotHandle(state.clone()),
        CultMeshSystemClock::default(),
        CultMeshRudpDocumentServerOptions::default(),
    )?;

    // Idunn runs this process as PID 1 of its own PID namespace, and a
    // namespace init ignores every signal it has not caught. Without this,
    // a stop is a ninety-second wait for SIGKILL, which is what fencing the
    // incumbent during a deployment costs its candidate.
    let stopping = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, Arc::clone(&stopping))
            .context("registering Odin's stop signal handler")?;
    }

    let bootstrap_started = Instant::now();
    let mut poll_failing_since = None;
    while !state.borrow_mut().try_activate()? {
        if stopping.load(Ordering::Relaxed) {
            eprintln!("Odin stopping before activation on request");
            return Ok(());
        }
        let progressed = poll_server(&state, &mut server, &mut poll_failing_since)?;
        ensure!(
            bootstrap_started.elapsed() < BOOTSTRAP_LEASE_TIMEOUT,
            "timed out waiting for Idunn to admit Odin's exact Warming proof and grant its lease"
        );
        if !progressed {
            thread::sleep(IDLE_POLL_INTERVAL);
        }
    }

    // Correlations the previous, target-keyed Odin left in this store are not
    // this contract's and would otherwise be served to the Verse as current.
    // Presence history is kept: the self publisher sequence continues from it.
    state.borrow().retire_legacy_correlations()?;
    // Once serving, only losing the write lease ends Odin (see `survive`).
    let mut timers = ServingTimers::default();
    loop {
        if stopping.load(Ordering::Relaxed) {
            eprintln!("Odin stopping on request");
            return Ok(());
        }
        if !serving_pass(&state, &mut server, &mut timers)? {
            thread::sleep(IDLE_POLL_INTERVAL);
        }
    }
}

/// A timer that has never fired is due, so the first pass refreshes and
/// publishes.
#[derive(Default)]
struct ServingTimers {
    last_heartbeat: Option<Instant>,
    last_projection_refresh: Option<Instant>,
    poll_failing_since: Option<Instant>,
}

type OdinServer = CultMeshRudpDocumentServer<SinkHandle, SnapshotHandle, CultMeshSystemClock>;

/// One turn of the serving loop: serve a datagram, refresh the topology, and
/// publish Odin's own presence when each is due. Returns whether the poll made
/// progress. It fails only for `WriteLeaseLost` or a dead socket.
fn serving_pass(
    state: &Rc<RefCell<RuntimeState>>,
    server: &mut OdinServer,
    timers: &mut ServingTimers,
) -> Result<bool> {
    let progressed = poll_server(state, server, &mut timers.poll_failing_since)?;
    // If a served request (`accept_raw_document` or `raw_snapshot`) detected
    // write-lease loss, end the serving loop immediately instead of waiting
    // for the next timer tick.
    state.borrow().check_write_lease_lost()?;
    if is_due(timers.last_projection_refresh, PROJECTION_REFRESH_INTERVAL) {
        let refreshed = state.borrow_mut().refresh_all_correlations();
        survive(&state.borrow(), "projection refresh", refreshed)?;
        timers.last_projection_refresh = Some(Instant::now());
    }
    if is_due(timers.last_heartbeat, HEARTBEAT_INTERVAL) {
        let published = state.borrow_mut().publish_self_presence("ready");
        survive(&state.borrow(), "self-presence publication", published)?;
        timers.last_heartbeat = Some(Instant::now());
    }
    Ok(progressed)
}

fn is_due(last: Option<Instant>, interval: Duration) -> bool {
    last.is_none_or(|last| last.elapsed() >= interval)
}

/// Odin held its process-write lease and no longer does: another incarnation
/// has been granted the state, or Idunn withdrew the grant. Serving on would be
/// a second writer, so this is the one serving-loop condition that ends Odin.
#[derive(Debug)]
struct WriteLeaseLost(String);

impl std::fmt::Display for WriteLeaseLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for WriteLeaseLost {}

/// The serving loop's failure policy. Odin's liveness is Odin's own: a failed
/// refresh, publication or read is logged and retried on the next pass, never
/// allowed to end the daemon. Only `WriteLeaseLost`, wherever in the error chain
/// it sits, is returned -- and, as a named temporary rule, so is
/// `PresenceAuthorityRefused`: a failure to establish Odin's OWN authority
/// (`require_own_projection`), or a self-presence that authority will never
/// admit (no verifiable authority, a signer that does not match the anchor, a
/// stored presence of this activation that no longer authenticates)
/// leaves a frozen presence that goes stale, and a stale Odin presence makes
/// `dependency_evidence` flip every dependent to not-Ready. Ending Odin lets
/// Idunn replace it. A host clock that has not yet reached the anchor's binding
/// is not such a failure (`reconcile`): it is retried. Deleted when Idunn
/// proves Odin by its own route challenge
/// (Idunn audit cut A3, operator question Q-O5).
fn survive<T>(state: &RuntimeState, what: &str, result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if error.downcast_ref::<WriteLeaseLost>().is_some()
                || error.downcast_ref::<PresenceAuthorityRefused>().is_some() =>
        {
            Err(error)
        }
        Err(error) => {
            state.log_repeating(what, format!("failed; retrying on the next pass: {error:#}"));
            Ok(None)
        }
    }
}

fn poll_server(
    state: &Rc<RefCell<RuntimeState>>,
    server: &mut OdinServer,
    failing_since: &mut Option<Instant>,
) -> Result<bool> {
    let result = server.poll_once();
    let state = state.borrow();
    let mut log_gate = state.log_gate.borrow_mut();
    settle_poll(result, failing_since, Instant::now(), &mut log_gate)
}

/// A failed poll is logged and retried. The socket failing every poll for
/// `POLL_FAILURE_LIMIT` is a dead socket, not a transient one; only then does
/// Odin end, so Idunn restarts it. Any successful poll clears the failure run.
fn settle_poll(
    result: Result<CultMeshRudpPollOutcome>,
    failing_since: &mut Option<Instant>,
    now: Instant,
    log_gate: &mut LogGate,
) -> Result<bool> {
    match result {
        Ok(outcome) => {
            *failing_since = None;
            Ok(progress_of(outcome, log_gate, now))
        }
        Err(error) => {
            let since = *failing_since.get_or_insert(now);
            ensure!(
                now.duration_since(since) < POLL_FAILURE_LIMIT,
                "Odin's RUDP socket has failed every poll for {POLL_FAILURE_LIMIT:?}: {error:#}"
            );
            log_gate.emit("RUDP poll", &format!("failed; retrying: {error:#}"), now);
            thread::sleep(POLL_FAILURE_BACKOFF);
            Ok(false)
        }
    }
}

/// An application rejection ends only the offending peer's session, which the
/// server has already done. It is rate-limited through `LogGate` and never ends
/// Odin.
fn progress_of(outcome: CultMeshRudpPollOutcome, log_gate: &mut LogGate, now: Instant) -> bool {
    match outcome {
        CultMeshRudpPollOutcome::Idle => false,
        CultMeshRudpPollOutcome::Handled => true,
        CultMeshRudpPollOutcome::ApplicationRejected(rejection) => {
            let subject = format!(
                "rejected CultMesh RUDP {:?} from {}",
                rejection.operation,
                rejection.session.remote_addr.ip()
            );
            log_gate.emit_per_subject(&subject, &rejection.reason.to_string(), now);
            true
        }
    }
}

fn parse_options(args: impl Iterator<Item = String>) -> Result<Options> {
    let mut args = args.peekable();
    let mut values = BTreeMap::new();
    while let Some(name) = args.next() {
        let name = name
            .strip_prefix("--")
            .with_context(|| format!("expected --option, got {name:?}"))?;
        ensure!(
            matches!(name, "state-root" | "idunn-projection" | "idunn-anchor"),
            "unsupported Odin option --{name}"
        );
        let value = args
            .next()
            .with_context(|| format!("missing value for --{name}"))?;
        ensure!(
            values
                .insert(name.to_owned(), PathBuf::from(value))
                .is_none(),
            "duplicate Odin option --{name}"
        );
    }
    let take = |name: &str| -> Result<PathBuf> {
        let path = values
            .get(name)
            .cloned()
            .with_context(|| format!("--{name} is required"))?;
        ensure!(path.is_absolute(), "--{name} must be an absolute path");
        Ok(path)
    };
    let options = Options {
        store: take("state-root")?.join(TOPOLOGY_SLOT),
        idunn_projection: take("idunn-projection")?,
        idunn_anchor: take("idunn-anchor")?,
    };
    ensure!(
        options.store != options.idunn_projection
            && options.store != options.idunn_anchor
            && options.idunn_projection != options.idunn_anchor,
        "Odin state root, Idunn projection, and Idunn anchor paths must be distinct"
    );
    Ok(options)
}

fn load_runtime_authority(
    bundle: &Path,
    signer_descriptors: (impl Read, impl Read),
) -> Result<RuntimeAuthority> {
    let (activation_credential, provider_identity) = signer_descriptors;
    ensure!(bundle.is_absolute(), "Idunn runtime bundle is not absolute");
    let (expected_key, expected_payload) = read_single_runtime_record(
        &bundle.join("expected.cc"),
        IdunnExpectedIncarnationRecord::TYPE,
        IDUNN_EXPECTED_INCARNATION_SCHEMA,
    )?;
    let expected = IdunnExpectedIncarnationRecord::decode_canonical(&expected_payload)?;
    ensure!(
        expected_key == expected.target,
        "Expected key is substituted"
    );
    let (activation_key, activation_payload) = read_single_runtime_record(
        &bundle.join("activation.cc"),
        IdunnRuntimeActivationRecord::TYPE,
        IDUNN_RUNTIME_ACTIVATION_SCHEMA,
    )?;
    let activation = IdunnRuntimeActivationRecord::decode_canonical(&activation_payload)?;
    ensure!(
        activation_key == expected.target,
        "activation key is substituted"
    );
    let expected_sha256 = expected.canonical_sha256()?;
    ensure!(
        activation.expected_projection_sha256 == expected_sha256
            && activation.runtime_id == expected.runtime_id,
        "activation does not bind Odin's Expected projection"
    );
    let activation_signer =
        IdunnRuntimeActivationSigner::from_credential_reader(activation_credential)?;
    ensure!(
        activation_signer.identity_id() == activation.activation_signer_identity_id
            && activation_signer.public_key() == activation.activation_signer_public_key,
        "activation credential does not belong to Odin's activation"
    );
    let provider_signer = open_service_identity_credential_reader::<GameCultProviderHealthIdentity>(
        provider_identity,
    )?;
    ensure!(
        provider_signer.entry().identity_id == expected.expected_signer_identity_id,
        "provider credential is not the signer selected by Expected"
    );
    Ok(RuntimeAuthority {
        expected,
        expected_sha256,
        activation_sha256: activation.canonical_sha256()?,
        activation,
        activation_signer,
        provider_signer,
    })
}

fn require_expected_contract(
    expected: &IdunnExpectedIncarnationRecord,
    bind: SocketAddr,
) -> Result<()> {
    ensure!(
        expected.target == TARGET
            && expected.health_contract == HEALTH_CONTRACT
            && expected.state_schema_generation.as_deref() == Some(STATE_SCHEMA_GENERATION)
            && expected.state_contract_sha256.as_deref() == Some(STATE_CONTRACT_SHA256)
            && expected.write_lease_required,
        "Odin Expected projection differs from its compiled runtime/state contract"
    );
    let route = expected
        .route
        .as_ref()
        .context("Odin Expected projection has no admitted route")?;
    ensure!(
        route.transport == "rudp" && route.candidate_endpoint == format!("rudp://{bind}"),
        "Odin candidate bind differs from Expected"
    );
    let capability = expected
        .capabilities
        .iter()
        .find(|capability| {
            capability.capability == RENDEZVOUS_CAPABILITY
                && capability.schema == RENDEZVOUS_SCHEMA
                && capability.compatibility == RENDEZVOUS_COMPATIBILITY
        })
        .context("Odin Expected projection omits its rendezvous capability")?;
    ensure!(
        capability.minimum_capacity > 0 && expected.capabilities.len() == 1,
        "Odin Expected capability set differs from its compiled contract"
    );
    ensure!(
        expected.dependencies.is_empty(),
        "Odin bootstrap cannot depend on a managed daemon"
    );
    Ok(())
}

fn read_single_runtime_record(
    path: &Path,
    expected_type: &str,
    expected_schema: &str,
) -> Result<(String, Vec<u8>)> {
    let entries = odin_daemon::read_regular_file_snapshot(path)?
        .with_context(|| format!("runtime authority store {} is absent", path.display()))?;
    let [envelope] = entries.as_slice() else {
        bail!("runtime authority store must contain exactly one record");
    };
    ensure!(
        envelope.r#type == expected_type && envelope.schema_id.as_deref() == Some(expected_schema),
        "runtime authority store has the wrong typed envelope"
    );
    Ok((envelope.key.clone(), envelope.payload.clone()))
}

#[cfg(unix)]
fn validate_inherited_signer_fd(fd: std::os::fd::RawFd, label: &str) -> Result<()> {
    // SAFETY: fcntl(F_GETFD / F_SETFD / F_GETFL), fstat, and poll on an integer fd
    // do not assume ownership; an unopened fd returns -1 / EBADF safely.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    ensure!(
        fd_flags != -1,
        "systemd signer descriptor {label} (fd {fd}) is not open"
    );
    let set_res = unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
    ensure!(
        set_res != -1,
        "failed to set FD_CLOEXEC on systemd signer descriptor {label} (fd {fd})"
    );
    let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(
        status_flags != -1,
        "failed to inspect flags on systemd signer descriptor {label} (fd {fd})"
    );
    #[cfg(target_os = "linux")]
    ensure!(
        (status_flags & libc::O_PATH) == 0,
        "systemd signer descriptor {label} (fd {fd}) must not be opened with O_PATH"
    );
    let accmode = status_flags & libc::O_ACCMODE;
    ensure!(
        accmode == libc::O_RDONLY || accmode == libc::O_RDWR,
        "systemd signer descriptor {label} (fd {fd}) is not readable"
    );
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    let stat_res = unsafe { libc::fstat(fd, &mut stat_buf) };
    ensure!(
        stat_res == 0,
        "failed to fstat systemd signer descriptor {label} (fd {fd})"
    );
    let file_type = stat_buf.st_mode & libc::S_IFMT;
    ensure!(
        file_type == libc::S_IFREG || file_type == libc::S_IFIFO,
        "systemd signer descriptor {label} (fd {fd}) must be a regular file or pipe"
    );
    if file_type == libc::S_IFIFO {
        // An O_RDWR FIFO keeps its own write end open (self-deadlocking read_to_end),
        // and an O_RDONLY pipe with a live writer blocks startup indefinitely until EOF.
        ensure!(
            accmode == libc::O_RDONLY,
            "systemd signer pipe descriptor {label} (fd {fd}) must be opened read-only"
        );
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let poll_res = unsafe { libc::poll(&mut pfd, 1, 0) };
        ensure!(
            poll_res >= 0 && (pfd.revents & libc::POLLHUP) != 0,
            "systemd signer pipe descriptor {label} (fd {fd}) still has an open writer"
        );
    }
    Ok(())
}

#[cfg(unix)]
fn take_runtime_signer_descriptors() -> Result<(File, File)> {
    let pid = required_environment(SYSTEMD_LISTEN_PID_ENVIRONMENT)?;
    let count = required_environment(SYSTEMD_LISTEN_FDS_ENVIRONMENT)?;
    let names = required_environment(SYSTEMD_LISTEN_FDNAMES_ENVIRONMENT)?;
    // LISTEN_PID cannot be compared to our own pid here. Idunn launches Odin
    // with PrivatePIDs=yes -- the private PID namespace is part of the
    // isolation it proves between a candidate and the incumbent -- and systemd
    // sets LISTEN_PID to the pid it knows, which is in the *outer* namespace.
    // Inside, /proc/self/status reports only the namespace-local pid, so the
    // value is not merely different, it names something this process cannot
    // observe. Requiring equality made every candidate exit immediately.
    //
    // Validate the descriptor count, exact name order, and kernel FD state
    // (open, readable regular file/pipe, FD_CLOEXEC set) BEFORE taking raw FD
    // ownership so stale LISTEN_* env vars can never alias FD 3 with a socket
    // or trigger an I/O-safety SIGABRT.
    ensure!(
        !pid.is_empty()
            && !pid.starts_with('0')
            && pid.bytes().all(|b| b.is_ascii_digit())
            && pid.parse::<libc::pid_t>().is_ok_and(|p| p > 0),
        "systemd passed an invalid listener pid"
    );
    ensure!(count == "2", "Odin requires exactly two signer descriptors");
    ensure!(
        names == format!("{ACTIVATION_SIGNER_FD_NAME}:{PROVIDER_SIGNER_FD_NAME}"),
        "systemd signer descriptor names or order differ from Idunn's contract"
    );
    validate_inherited_signer_fd(SYSTEMD_LISTEN_FDS_START, ACTIVATION_SIGNER_FD_NAME)?;
    validate_inherited_signer_fd(SYSTEMD_LISTEN_FDS_START + 1, PROVIDER_SIGNER_FD_NAME)?;
    // SAFETY: `take_runtime_signer_descriptors` runs before binding any socket
    // or opening any file, and both FDs 3 and 4 have just been verified open,
    // readable regular files/pipes with FD_CLOEXEC set.
    let activation = unsafe { File::from_raw_fd(SYSTEMD_LISTEN_FDS_START) };
    // SAFETY: descriptor 4 is distinct and verified above.
    let provider = unsafe { File::from_raw_fd(SYSTEMD_LISTEN_FDS_START + 1) };
    Ok((activation, provider))
}

#[cfg(not(unix))]
fn take_runtime_signer_descriptors() -> Result<(File, File)> {
    bail!("systemd LISTEN_FDS signer handoff is only supported on Unix")
}

fn read_trust_anchor<P: ServiceIdentityProfile>(path: &Path) -> Result<ServiceIdentityTrustAnchor> {
    let entries = odin_daemon::read_regular_file_snapshot(path)?
        .with_context(|| format!("service trust-anchor store {} is absent", path.display()))?;
    let [envelope] = entries.as_slice() else {
        bail!("service trust-anchor store must contain exactly one document");
    };
    ensure!(
        envelope.r#type == P::TRUST_ANCHOR_TYPE
            && envelope.key == P::TRUST_ANCHOR_KEY
            && envelope.schema_id.as_deref() == Some(P::TRUST_ANCHOR_SCHEMA),
        "service trust anchor belongs to another identity profile"
    );
    let anchor: ServiceIdentityTrustAnchor = cultcache_rs::decode_payload(&envelope.payload)?;
    ensure!(
        rmp_serde::to_vec(&anchor)? == envelope.payload
            && anchor.schema_version == P::TRUST_ANCHOR_SCHEMA
            && derive_service_identity_id::<P>(&anchor.public_key)? == anchor.identity_id,
        "service trust anchor is noncanonical or self-inconsistent"
    );
    Ok(anchor)
}

/// The one incarnation this process is: its bundle's Expected digest.
fn self_incarnation(authority: &RuntimeAuthority) -> IncarnationRef {
    IncarnationRef::new(TARGET, authority.expected_sha256.clone())
}

fn acquire_process_write_lease(
    path: &Path,
    authority: &RuntimeAuthority,
    recent_warming: &VecDeque<(String, u64)>,
) -> Result<Option<ProcessWriteLeaseGuard>> {
    let Some(observed) = read_process_write_lease(path)? else {
        return Ok(None);
    };
    let now = unix_millis()?;
    let warming_is_ours =
        recent_warming_proof(recent_warming, &observed.warming_presence_sha256, now);
    let exact_incarnation = observed.target == authority.expected.target
        && observed.expected_projection_sha256 == authority.expected_sha256
        && observed.plan_id == authority.expected.plan_id
        && observed.incarnation_id == authority.expected.incarnation_id
        && observed.sealed_release_id == authority.expected.sealed_release_id
        && observed.activation_witness_sha256 == authority.activation_sha256
        && Some(observed.state_schema_generation.as_str())
            == authority.expected.state_schema_generation.as_deref()
        && Some(observed.state_contract_sha256.as_str())
            == authority.expected.state_contract_sha256.as_deref()
        && observed.runtime_id == authority.expected.runtime_id
        && observed.runtime_instance_id == authority.activation.runtime_instance_id;
    if !warming_is_ours || !exact_incarnation {
        return Ok(None);
    }
    let lock_path = sibling_lock_path(path)?;
    let lock = OpenOptions::new()
        .read(true)
        .open(&lock_path)
        .with_context(|| format!("opening process-write-lease lock {}", lock_path.display()))?;
    FileExt::lock_shared(&lock)?;
    let current = read_process_write_lease(path)?
        .context("process-write lease disappeared while acquiring its lifetime lock")?;
    ensure!(
        current == observed,
        "process-write lease changed while acquiring its lifetime lock"
    );
    Ok(Some(ProcessWriteLeaseGuard {
        _lock: lock,
        sha256: current.canonical_sha256()?,
        record: current,
    }))
}

fn remember_recent_warming_proof(
    recent_warming: &mut VecDeque<(String, u64)>,
    sha256: String,
    now: u64,
) {
    while recent_warming
        .front()
        .is_some_and(|(_, issued)| now.saturating_sub(*issued) > WARMING_PROOF_LIFETIME_MILLIS)
    {
        recent_warming.pop_front();
    }
    recent_warming.push_back((sha256, now));
    while recent_warming.len() > MAX_RECENT_WARMING_PROOFS {
        recent_warming.pop_front();
    }
}

fn recent_warming_proof(
    recent_warming: &VecDeque<(String, u64)>,
    expected_sha256: &str,
    now: u64,
) -> bool {
    recent_warming.iter().any(|(sha256, issued)| {
        sha256 == expected_sha256 && now.saturating_sub(*issued) <= WARMING_PROOF_LIFETIME_MILLIS
    })
}

fn read_process_write_lease(path: &Path) -> Result<Option<IdunnProcessWriteLeaseRecord>> {
    let Some(entries) = read_regular_file_snapshot(path)? else {
        return Ok(None);
    };
    let [envelope] = entries.as_slice() else {
        ensure!(entries.is_empty(), "process-write-lease store is ambiguous");
        return Ok(None);
    };
    ensure!(
        envelope.r#type == IdunnProcessWriteLeaseRecord::TYPE
            && envelope.schema_id.as_deref() == Some(IDUNN_PROCESS_WRITE_LEASE_SCHEMA),
        "process-write-lease store has the wrong typed envelope"
    );
    let lease = IdunnProcessWriteLeaseRecord::decode_canonical(&envelope.payload)?;
    ensure!(
        envelope.key == lease.target,
        "process-write-lease key differs from its target"
    );
    Ok(Some(lease))
}

/// Deterministic ranking for selecting the winning incarnation's presence when
/// Idunn projects incumbent and candidate incarnations simultaneously during a
/// blue/green deploy window.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PresenceRank {
    lease_bound: bool,
    is_active: bool,
    observed_at_ms: u64,
    publisher_sequence: u64,
    incarnation_key: String,
}

/// The highest publisher sequence Odin's own signer has stored, so the next
/// presence continues from it. Only presences keyed under Odin's own target
/// whose Ed25519 signature verifies under Odin's provider key are trusted, so
/// forged unsigned records cannot exhaust `publisher_sequence` at startup.
fn prior_self_publisher_sequence(
    path: &Path,
    signer_identity_id: &str,
    signer_public_key: &[u8],
) -> Result<u64> {
    let Some(entries) = read_regular_file_snapshot(path)? else {
        return Ok(0);
    };
    Ok(entries
        .into_iter()
        .filter(|entry| {
            entry.r#type == GameCultRuntimePresenceHealthRecord::TYPE
                && entry.key.starts_with(TARGET)
        })
        .filter_map(|entry| match decode_presence(&entry.payload) {
            Ok(presence) => Some(presence),
            Err(error) => {
                eprintln!(
                    "Odin startup skipped its stored presence {}: {error:#}",
                    entry.key
                );
                None
            }
        })
        .filter(|presence| {
            if presence.target != TARGET || presence.signer_identity_id != signer_identity_id {
                return false;
            }
            let Ok(proof_payload) = presence.canonical_proof_payload() else {
                return false;
            };
            verify_service_identity_signature_with_public_key::<
                GameCultProviderHealthIdentity,
                GameCultRuntimePresenceHealthPurpose,
            >(
                signer_public_key,
                &proof_payload,
                &ServiceIdentitySignature {
                    identity_id: presence.signer_identity_id.clone(),
                    signature: presence.signature.clone(),
                },
            )
            .is_ok()
        })
        .map(|presence| presence.publisher_sequence)
        .max()
        .unwrap_or(0))
}

/// The document namespaces providers publish to the rendezvous. A provider's
/// document is stored and served back only under one of these; Odin's own
/// records (correlations, the publisher watermark, every `odin.*` type) and
/// Idunn's projected authority live in namespaces no provider can name, so a
/// peer cannot write them and the catalog cannot serve them.
///
/// The list is evidence, not a guess: each entry is a namespace some GameCult
/// source publishes to Odin's catalog connection, and the publisher is named
/// here so the next edit can check it. Add a namespace only with its publisher.
///   ghostlight     Ghostlight, `ghostlight.schema_catalog.v1`
///                  (schema: CultLib `packages/cultcache-ts/src/swarm-documents.ts`)
///   heimdall       Heimdall `src/odin-publication.ts` via `src/verse-state.ts`,
///                  `heimdall.command_boundary.v1`
///   muninn         Muninn `crates/muninn-contracts/src/records.rs`,
///                  `muninn.obs_stream_catalog.v1`
///   sleipnir       Sleipnir, `sleipnir.input_mapping.v1`
///                  (schema: CultLib `packages/cultcache-ts/src/swarm-documents.ts`)
///   gamecult.eve   Eve providers (Heimdall `src/odin-publication.ts`, Muninn,
///                  AetheriaEve): `provider_advertisement`, `surface`,
///                  `surface_state`, `plugin_advertisement`
///   gamecult.model Epiphany `epiphany-core/src/atlas/transport.rs`,
///                  `gamecult.model.atlas_publication.v0`
///   gamecult.aetheria  AetheriaEve `Aetheria.State.Daemon/Program.cs`,
///                  `gamecult.aetheria.asset_manifest.v1`
const PEER_DOCUMENT_NAMESPACES: &[&str] = &[
    "ghostlight",
    "heimdall",
    "muninn",
    "sleipnir",
    "gamecult.eve",
    "gamecult.model",
    "gamecult.aetheria",
];

/// Whole document types published under no dotted namespace: Muninn's media
/// stream advertisement and Ratatoskr/Muninn's request for it (`gamecult.media`
/// is their prefix, `_stream_advertisement` and `_stream_request` are not a
/// segment of it). Publisher: Muninn `crates/muninn-daemon/src/main.rs`
/// (`GAMECULT_MEDIA_STREAM_ADVERTISEMENT_SCHEMA`, `GAMECULT_MEDIA_STREAM_REQUEST_SCHEMA`).
const PEER_DOCUMENT_TYPES: &[&str] = &[
    "gamecult.media_stream_advertisement",
    "gamecult.media_stream_request",
];

fn is_peer_document_type(document_type: &str) -> bool {
    PEER_DOCUMENT_TYPES.contains(&document_type)
        || PEER_DOCUMENT_NAMESPACES.iter().any(|namespace| {
            document_type
                .strip_prefix(namespace)
                .is_some_and(|rest| rest.starts_with('.'))
        })
}

fn persist_generic_document(path: &Path, document: &CultNetRawDocumentRecord) -> Result<()> {
    validate_raw_document_shape(document)?;
    let document_type = document_type_for_schema(&document.schema_id)?;
    ensure!(
        is_peer_document_type(&document_type),
        "Odin accepts no {document_type} document from a provider"
    );
    let replacement = CultCacheEnvelope {
        key: document.record_key.clone(),
        r#type: document_type.clone(),
        payload: document.payload.clone(),
        stored_at: document.stored_at.clone(),
        schema_id: Some(document.schema_id.clone()),
    };
    let store = SingleFileMessagePackBackingStore::new(path);
    for _ in 0..CAS_ATTEMPTS {
        let entries = read_regular_file_snapshot(path)?.unwrap_or_default();
        let mut matches = entries
            .iter()
            .filter(|entry| entry.r#type == document_type && entry.key == document.record_key);
        let current = matches.next().cloned();
        ensure!(
            matches.next().is_none(),
            "generic CultCache identity is ambiguous"
        );
        if current.as_ref() == Some(&replacement) {
            return Ok(());
        }
        if store.compare_exchange(
            &[CultCacheExpectedEnvelope {
                key: document.record_key.clone(),
                r#type: document_type.clone(),
                current,
            }],
            std::slice::from_ref(&replacement),
        )? {
            return Ok(());
        }
    }
    bail!("Odin catalog changed repeatedly while persisting a provider document")
}

fn document_type_for_schema(schema_id: &str) -> Result<String> {
    ensure!(
        !schema_id.is_empty()
            && schema_id.len() <= MAX_SCHEMA_ID_BYTES
            && schema_id.trim() == schema_id
            && !schema_id.chars().any(char::is_control),
        "provider schema id is empty, oversized, padded, or contains control characters"
    );
    let Some((prefix, version)) = schema_id.rsplit_once(".v") else {
        bail!("provider schema id has no explicit version suffix");
    };
    ensure!(
        !prefix.is_empty()
            && !version.is_empty()
            && version.chars().all(|value| value.is_ascii_digit()),
        "provider schema id has an invalid version suffix"
    );
    ensure!(
        prefix.split('.').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        }),
        "provider schema id contains empty or invalid segments"
    );
    Ok(prefix.into())
}

fn validate_raw_document_shape(document: &CultNetRawDocumentRecord) -> Result<()> {
    ensure!(
        document.payload_encoding == CultNetRawPayloadEncoding::Messagepack
            && !document.record_key.is_empty()
            && document.record_key.len() <= MAX_RECORD_KEY_BYTES
            && document.record_key.trim() == document.record_key
            && !document.record_key.chars().any(char::is_control)
            && !document.payload.is_empty(),
        "raw provider document has an invalid key, encoding, or payload"
    );
    document_type_for_schema(&document.schema_id)?;
    // TODO(cultlib-upgrade): replace with `cultcache_rs::validate_msgpack_payload`
    // once Idunn+Odin migrate projection keys off multi-type shared keys for
    // CultLib >= d73c671 (`SchemaConflictError` on shared keys).
    validate_bounded_msgpack_payload(&document.payload)
        .context("raw provider document payload is not a valid bounded MessagePack value")?;
    DateTime::parse_from_rfc3339(&document.stored_at)
        .context("raw provider document has an invalid stored_at")?;
    Ok(())
}

/// Iterative strict single-value MessagePack validator (max container depth 256).
/// Rejects empty buffers, `0xc1`, truncated strings/bins/exts/scalars, unclosed
/// containers, depth > 256, and trailing bytes.
fn validate_bounded_msgpack_payload(bytes: &[u8]) -> Result<()> {
    const MAX_DEPTH: usize = 256;
    ensure!(!bytes.is_empty(), "empty MessagePack payload");
    let mut pos = 0usize;
    let mut stack: Vec<usize> = vec![1];
    let take = |pos: &mut usize, n: usize| -> Result<&[u8]> {
        let end = pos
            .checked_add(n)
            .context("MessagePack length overflow")?;
        ensure!(end <= bytes.len(), "truncated MessagePack payload");
        let slice = &bytes[*pos..end];
        *pos = end;
        Ok(slice)
    };
    while let Some(remaining) = stack.last_mut() {
        if *remaining == 0 {
            stack.pop();
            continue;
        }
        *remaining -= 1;
        let marker = take(&mut pos, 1)?[0];
        let mut push_container = |items: usize| -> Result<()> {
            ensure!(
                stack.len() <= MAX_DEPTH,
                "MessagePack nesting depth exceeds {MAX_DEPTH}"
            );
            if items > 0 {
                stack.push(items);
            }
            Ok(())
        };
        match marker {
            0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => {}
            0xc1 => bail!("invalid MessagePack never-used marker 0xc1"),
            0x80..=0x8f => {
                let pairs = usize::from(marker & 0x0f);
                push_container(pairs * 2)?;
            }
            0x90..=0x9f => {
                let elems = usize::from(marker & 0x0f);
                push_container(elems)?;
            }
            0xa0..=0xbf => {
                let len = usize::from(marker & 0x1f);
                let s = take(&mut pos, len)?;
                std::str::from_utf8(s).context("invalid UTF-8 in MessagePack string")?;
            }
            0xc4 => {
                let len = usize::from(take(&mut pos, 1)?[0]);
                take(&mut pos, len)?;
            }
            0xd9 => {
                let len = usize::from(take(&mut pos, 1)?[0]);
                let s = take(&mut pos, len)?;
                std::str::from_utf8(s).context("invalid UTF-8 in MessagePack string")?;
            }
            0xc5 => {
                let b = take(&mut pos, 2)?;
                let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
                take(&mut pos, len)?;
            }
            0xda => {
                let b = take(&mut pos, 2)?;
                let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
                let s = take(&mut pos, len)?;
                std::str::from_utf8(s).context("invalid UTF-8 in MessagePack string")?;
            }
            0xc6 => {
                let b = take(&mut pos, 4)?;
                let len = usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .context("MessagePack length overflows usize")?;
                take(&mut pos, len)?;
            }
            0xdb => {
                let b = take(&mut pos, 4)?;
                let len = usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .context("MessagePack length overflows usize")?;
                let s = take(&mut pos, len)?;
                std::str::from_utf8(s).context("invalid UTF-8 in MessagePack string")?;
            }
            0xc7 => {
                let len = usize::from(take(&mut pos, 1)?[0]);
                take(&mut pos, 1)?; // ext type
                take(&mut pos, len)?;
            }
            0xc8 => {
                let b = take(&mut pos, 2)?;
                let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
                take(&mut pos, 1)?; // ext type
                take(&mut pos, len)?;
            }
            0xc9 => {
                let b = take(&mut pos, 4)?;
                let len = usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .context("MessagePack ext length overflows usize")?;
                take(&mut pos, 1)?; // ext type
                take(&mut pos, len)?;
            }
            0xca | 0xce | 0xd2 => {
                take(&mut pos, 4)?;
            }
            0xcb | 0xcf | 0xd3 => {
                take(&mut pos, 8)?;
            }
            0xcc | 0xd0 => {
                take(&mut pos, 1)?;
            }
            0xcd | 0xd1 => {
                take(&mut pos, 2)?;
            }
            0xd4 => {
                take(&mut pos, 2)?;
            }
            0xd5 => {
                take(&mut pos, 3)?;
            }
            0xd6 => {
                take(&mut pos, 5)?;
            }
            0xd7 => {
                take(&mut pos, 9)?;
            }
            0xd8 => {
                take(&mut pos, 17)?;
            }
            0xdc => {
                let b = take(&mut pos, 2)?;
                let elems = usize::from(u16::from_be_bytes([b[0], b[1]]));
                push_container(elems)?;
            }
            0xdd => {
                let b = take(&mut pos, 4)?;
                let elems = usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .context("MessagePack array length overflows usize")?;
                push_container(elems)?;
            }
            0xde => {
                let b = take(&mut pos, 2)?;
                let pairs = usize::from(u16::from_be_bytes([b[0], b[1]]));
                push_container(pairs.checked_mul(2).context("MessagePack map length overflow")?)?;
            }
            0xdf => {
                let b = take(&mut pos, 4)?;
                let pairs = usize::try_from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .context("MessagePack map length overflows usize")?;
                push_container(pairs.checked_mul(2).context("MessagePack map length overflow")?)?;
            }
        }
    }
    ensure!(pos == bytes.len(), "trailing bytes after MessagePack value");
    Ok(())
}

/// Every incarnation Idunn currently projects, of every target, and every
/// incarnation Odin holds a correlation for, projected or not (the latter are
/// refreshed so their correlations are withdrawn). Only the keys are read:
/// decoding a record is the refresh of that one incarnation, so a record that
/// will not decode cannot make the list unreadable.
///
/// Records keyed by anything but an incarnation key are not this contract's and
/// are skipped, not refused: a projection written by an older Idunn projects
/// nothing this daemon acts on, and a correlation written by the previous,
/// target-keyed Odin is retired at activation (`retire_legacy_correlations`).
fn incarnation_keys(path: &Path, record_type: &str) -> Result<BTreeSet<IncarnationRef>> {
    let Some(entries) = read_regular_file_snapshot(path)? else {
        return Ok(BTreeSet::new());
    };
    Ok(entries
        .into_iter()
        .filter(|entry| entry.r#type == record_type)
        .filter_map(|entry| IncarnationRef::parse_key(&entry.key))
        .collect())
}

fn validate_snapshot_filters(query: &CultMeshRudpSnapshotQuery) -> Result<()> {
    ensure!(
        !query.message_id.is_empty()
            && query.message_id.len() <= MAX_MESSAGE_ID_BYTES
            && query.message_id.trim() == query.message_id
            && !query.message_id.chars().any(char::is_control),
        "snapshot message id is empty, oversized, padded, or contains control characters"
    );
    for (label, max_len, values) in [
        ("schema", MAX_SCHEMA_ID_BYTES, query.schema_ids.as_ref()),
        ("record key", MAX_RECORD_KEY_BYTES, query.record_keys.as_ref()),
    ] {
        if let Some(values) = values {
            ensure!(
                !values.is_empty() && values.len() <= MAX_FILTER_VALUES,
                "snapshot {label} filter is empty or oversized"
            );
            let unique = values.iter().collect::<BTreeSet<_>>();
            ensure!(
                unique.len() == values.len()
                    && values.iter().all(|value| {
                        !value.is_empty()
                            && value.len() <= max_len
                            && value.trim() == value
                            && !value.chars().any(char::is_control)
                    }),
                "snapshot {label} filter is duplicated, empty, oversized, padded, or contains control characters"
            );
        }
    }
    Ok(())
}

fn exact_self_presence_query(query: &CultMeshRudpSnapshotQuery) -> bool {
    !query.message_id.is_empty()
        && query.message_id.len() <= MAX_MESSAGE_ID_BYTES
        && query.message_id.trim() == query.message_id
        && !query.message_id.chars().any(char::is_control)
        && query.schema_ids.as_deref() == Some(&[GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.to_owned()])
        && query.record_keys.as_deref() == Some(&[TARGET.to_owned()])
}

fn query_allows(query: &CultMeshRudpSnapshotQuery, document: &CultNetRawDocumentRecord) -> bool {
    query
        .schema_ids
        .as_ref()
        .is_none_or(|values| values.contains(&document.schema_id))
        && query
            .record_keys
            .as_ref()
            .is_none_or(|values| values.contains(&document.record_key))
}

fn sibling_lock_path(path: &Path) -> Result<PathBuf> {
    let mut name = path
        .file_name()
        .context("CultCache authority path has no filename")?
        .to_os_string();
    name.push(".lock");
    Ok(path.with_file_name(name))
}

fn required_environment(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty() && value.trim() == value)
        .with_context(|| format!("{name} is required for an Idunn-managed Odin"))
}

fn unix_millis() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock predates Unix epoch")?
        .as_millis()
        .try_into()
        .context("Unix time exceeds u64")
}

fn rfc3339_millis(value: u64) -> Result<String> {
    let millis: i64 = value
        .try_into()
        .context("timestamp exceeds RFC3339 range")?;
    Ok(DateTime::<Utc>::from_timestamp_millis(millis)
        .context("timestamp exceeds RFC3339 range")?
        .to_rfc3339())
}

#[cfg(test)]
mod tests {
    use cultnet_rs::{
        CultNetMessage, CultNetRudpReliableSendStatus, CultNetRudpSocketTransportConnection,
        CultNetRudpSocketTransportOptions, CultNetWireContract,
        GAMECULT_RUNTIME_PRESENCE_HEALTH_SIGNING_PURPOSE, GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA,
        GameCultServiceTrustAnchorRecord, IdunnExpectedCapability, IdunnExpectedRoute,
        IdunnRuntimeActivationLaunch, ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA,
        encode_cultnet_message_to_vec, enroll_service_identity_at,
    };

    use super::*;

    #[test]
    fn options_are_exact_and_absolute() {
        let parsed = parse_options(
            [
                "--state-root",
                "/var/lib/gamecult/odin-v2",
                "--idunn-projection",
                "/var/lib/gamecult/idunn-projection/topology.cc",
                "--idunn-anchor",
                "/etc/gamecult/idunn/idunn-public-anchor.cc",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            parsed.store,
            Path::new("/var/lib/gamecult/odin-v2/topology.cc")
        );
        // The store path is derived from the slot, never supplied: naming it
        // directly would let a binding place Odin's state outside the root
        // Idunn hardened.
        assert!(
            parse_options(
                [
                    "--store",
                    "/var/lib/gamecult/odin-v2/topology.cc",
                    "--idunn-projection",
                    "/p",
                    "--idunn-anchor",
                    "/a"
                ]
                .into_iter()
                .map(str::to_owned)
            )
            .is_err()
        );
        assert!(
            parse_options(
                [
                    "--state-root",
                    "relative",
                    "--idunn-projection",
                    "/p",
                    "--idunn-anchor",
                    "/a"
                ]
                .into_iter()
                .map(str::to_owned)
            )
            .is_err()
        );
    }

    #[test]
    fn schema_to_document_type_is_versioned_and_deterministic() {
        assert_eq!(
            document_type_for_schema("heimdall.command_boundary.v1").unwrap(),
            "heimdall.command_boundary"
        );
        for value in ["heimdall.command_boundary", "heimdall.v", ".v1", " x.v1"] {
            assert!(document_type_for_schema(value).is_err());
        }
    }

    #[test]
    fn only_exact_singleton_self_presence_query_is_a_route_challenge() {
        let exact = CultMeshRudpSnapshotQuery {
            session: cultmesh_rs::CultMeshRudpSessionKey {
                remote_addr: "127.0.0.1:1".parse().unwrap(),
                connection_id: 7,
            },
            message_id: "challenge".into(),
            requested_at_unix_millis: 1,
            schema_ids: Some(vec![GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()]),
            record_keys: Some(vec![TARGET.into()]),
        };
        assert!(exact_self_presence_query(&exact));
        let mut broad = exact.clone();
        broad.record_keys = None;
        assert!(!exact_self_presence_query(&broad));
    }

    #[test]
    fn first_odin_accepts_only_recent_provider_owned_warming_proofs() {
        let mut proofs = VecDeque::new();
        remember_recent_warming_proof(&mut proofs, "warming-one".into(), 100);
        assert!(recent_warming_proof(
            &proofs,
            "warming-one",
            100 + WARMING_PROOF_LIFETIME_MILLIS,
        ));
        assert!(!recent_warming_proof(
            &proofs,
            "warming-one",
            101 + WARMING_PROOF_LIFETIME_MILLIS,
        ));
        assert!(!recent_warming_proof(&proofs, "foreign-proof", 100));

        for index in 0..=MAX_RECENT_WARMING_PROOFS {
            remember_recent_warming_proof(&mut proofs, format!("warming-{index}"), 200);
        }
        assert_eq!(proofs.len(), MAX_RECENT_WARMING_PROOFS);
        assert_eq!(proofs.back().unwrap().0, "warming-64");
        assert!(!proofs.iter().any(|(proof, _)| proof == "warming-one"));
    }

    // ---- serving-loop liveness -------------------------------------------

    fn digest(byte: char) -> String {
        format!("sha256-{}", byte.to_string().repeat(64))
    }

    /// Odin as Idunn admits it: a real activation, provider anchor, write
    /// lease and projection on disk, `try_activate` run for real, and the
    /// production RUDP server bound to the candidate socket the Expected names.
    struct OdinWorld {
        _temp: tempfile::TempDir,
        state: Rc<RefCell<RuntimeState>>,
        server: OdinServer,
        timers: ServingTimers,
        store: PathBuf,
        lease_path: PathBuf,
        provider_identity_id: String,
        lease: IdunnProcessWriteLeaseRecord,
    }

    fn write_single_record(path: &Path, envelope: CultCacheEnvelope) -> Result<()> {
        let store = SingleFileMessagePackBackingStore::new(path);
        let current = read_regular_file_snapshot(path)?.unwrap_or_default();
        ensure!(
            store.compare_exchange_snapshot(&current, &[envelope])?,
            "test store CAS failed"
        );
        Ok(())
    }

    fn lease_envelope(lease: &IdunnProcessWriteLeaseRecord) -> Result<CultCacheEnvelope> {
        Ok(CultCacheEnvelope {
            key: lease.target.clone(),
            r#type: IdunnProcessWriteLeaseRecord::TYPE.into(),
            payload: lease.canonical_bytes()?,
            stored_at: rfc3339_millis(lease.issued_at_unix_millis)?,
            schema_id: Some(IDUNN_PROCESS_WRITE_LEASE_SCHEMA.into()),
        })
    }

    fn activated_odin() -> Result<OdinWorld> {
        activated_odin_serving(CultMeshRudpDocumentServerOptions::default())
    }

    /// The same world with the production server bound under `options`.
    fn activated_odin_serving(options: CultMeshRudpDocumentServerOptions) -> Result<OdinWorld> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let candidate = socket.local_addr()?;
        let now = unix_millis()?;
        let idunn_signer =
            enroll_service_identity_at::<IdunnServiceIdentity>(&root.join("idunn.cc"))?;
        let idunn_anchor = idunn_signer.trust_anchor()?;
        let odin_signer =
            enroll_service_identity_at::<OdinTopologyIdentity>(&root.join("odin-topology.cc"))?;
        let provider_signer = enroll_service_identity_at::<GameCultProviderHealthIdentity>(
            &root.join("odin-provider.cc"),
        )?;
        let expected = IdunnExpectedIncarnationRecord {
            schema_version: IDUNN_EXPECTED_INCARNATION_SCHEMA.into(),
            target: TARGET.into(),
            plan_id: digest('1'),
            incarnation_id: "odin/generation-1".into(),
            sealed_release_id: digest('2'),
            source_repository: "github.com/GameCult/Odin".into(),
            source_revision: "3".repeat(40),
            recipe_sha256: digest('4'),
            runtime_id: "odin-runtime".into(),
            expected_signer_identity_id: provider_signer.entry().identity_id.clone(),
            health_contract: HEALTH_CONTRACT.into(),
            artifact_sha256: digest('5'),
            state_schema_generation: Some(STATE_SCHEMA_GENERATION.into()),
            state_contract_sha256: Some(STATE_CONTRACT_SHA256.into()),
            write_lease_required: true,
            route: Some(IdunnExpectedRoute {
                route_id: "odin-route".into(),
                transport: "rudp".into(),
                stable_endpoint: "rudp://odin.internal:1000".into(),
                candidate_endpoint: format!("rudp://{candidate}"),
            }),
            capabilities: vec![IdunnExpectedCapability {
                capability: RENDEZVOUS_CAPABILITY.into(),
                schema: RENDEZVOUS_SCHEMA.into(),
                compatibility: RENDEZVOUS_COMPATIBILITY.into(),
                minimum_capacity: 1,
            }],
            dependencies: Vec::new(),
        };
        expected.validate()?;
        require_expected_contract(&expected, candidate)?;
        let launch =
            IdunnRuntimeActivationLaunch::issue(&expected, digest('7'), now - 20, &idunn_signer)?;
        let activation = launch.activation().clone();
        let mut credential = Vec::new();
        launch.write_credential(&mut credential)?;
        let activation_signer =
            IdunnRuntimeActivationSigner::from_credential_reader(credential.as_slice())?;
        let provider_anchor = GameCultServiceTrustAnchorRecord {
            schema_version: GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA.into(),
            trust_anchor_id: format!("root/{TARGET}/runtime-presence"),
            service_id: TARGET.into(),
            runtime_id: expected.runtime_id.clone(),
            signer_identity_id: provider_signer.entry().identity_id.clone(),
            signer_public_key: provider_signer.entry().public_key.clone(),
            signature_algorithm: "ed25519".into(),
            signing_purpose: GAMECULT_RUNTIME_PRESENCE_HEALTH_SIGNING_PURPOSE.into(),
            signed_schema: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
            binding_authority: "root".into(),
            bound_at_unix_millis: now - 100,
            expires_at_unix_millis: None,
            private_state_exposed: false,
        };
        let provider_identity_id = provider_signer.entry().identity_id.clone();
        let expected_sha256 = expected.canonical_sha256()?;
        let authority_material = RuntimeAuthority {
            activation_sha256: activation.canonical_sha256()?,
            expected_sha256: expected_sha256.clone(),
            expected: expected.clone(),
            activation: activation.clone(),
            activation_signer,
            provider_signer,
        };
        let store = root.join(TOPOLOGY_SLOT);
        let projection_path = root.join("idunn-projection.cc");
        let lease_path = root.join("process-write-lease.cc");
        let mut runtime = RuntimeState {
            options: Options {
                store: store.clone(),
                idunn_projection: projection_path.clone(),
                idunn_anchor: root.join("unused-idunn-anchor.cc"),
            },
            candidate,
            authority_material,
            idunn_anchor: Some(idunn_anchor),
            topology_signer: Some(odin_signer),
            topology: None,
            write_lease: None,
            write_lease_path: lease_path.clone(),
            write_lease_lost: RefCell::new(None),
            recent_warming_proofs: VecDeque::new(),
            publisher_sequence: 0,
            log_gate: RefCell::default(),
        };

        // The lease names the Warming presence Odin signed for Idunn's probe.
        let warming = runtime.signed_presence_document("warming", "test warming")?;
        let lease = IdunnProcessWriteLeaseRecord {
            schema_version: IDUNN_PROCESS_WRITE_LEASE_SCHEMA.into(),
            target: TARGET.into(),
            expected_projection_sha256: expected_sha256,
            plan_id: expected.plan_id.clone(),
            incarnation_id: expected.incarnation_id.clone(),
            sealed_release_id: expected.sealed_release_id.clone(),
            activation_witness_sha256: activation.canonical_sha256()?,
            state_schema_generation: STATE_SCHEMA_GENERATION.into(),
            state_contract_sha256: STATE_CONTRACT_SHA256.into(),
            runtime_id: expected.runtime_id.clone(),
            runtime_instance_id: activation.runtime_instance_id.clone(),
            warming_presence_sha256: decode_presence(&warming.payload)?.canonical_sha256()?,
            lease_epoch: 1,
            issued_at_unix_millis: now - 5,
        };
        write_single_record(&lease_path, lease_envelope(&lease)?)?;
        File::create(sibling_lock_path(&lease_path)?)?;

        let incarnation_key = IncarnationRef::of(&expected)?.key();
        let mut projected_lease = lease_envelope(&lease)?;
        projected_lease.key = incarnation_key.clone();
        let projection = vec![
            CultCacheEnvelope {
                key: incarnation_key.clone(),
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: expected.canonical_bytes()?,
                stored_at: rfc3339_millis(now - 30)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            },
            CultCacheEnvelope {
                key: provider_anchor.trust_anchor_id.clone(),
                r#type: GameCultServiceTrustAnchorRecord::TYPE.into(),
                payload: rmp_serde::to_vec(&provider_anchor)?,
                stored_at: rfc3339_millis(provider_anchor.bound_at_unix_millis)?,
                schema_id: Some(GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA.into()),
            },
            CultCacheEnvelope {
                key: incarnation_key,
                r#type: IdunnRuntimeActivationRecord::TYPE.into(),
                payload: activation.canonical_bytes()?,
                stored_at: rfc3339_millis(activation.issued_at_unix_millis)?,
                schema_id: Some(IDUNN_RUNTIME_ACTIVATION_SCHEMA.into()),
            },
            projected_lease,
        ];
        ensure!(
            SingleFileMessagePackBackingStore::new(&projection_path)
                .compare_exchange_snapshot(&[], &projection)?,
            "test projection CAS failed"
        );

        ensure!(
            runtime.try_activate()?,
            "Odin did not activate in the fixture"
        );
        let state = Rc::new(RefCell::new(runtime));
        let server = CultMeshRudpDocumentServer::new(
            socket,
            SinkHandle(state.clone()),
            SnapshotHandle(state.clone()),
            CultMeshSystemClock::default(),
            options,
        )?;
        Ok(OdinWorld {
            _temp: temp,
            state,
            server,
            timers: ServingTimers::default(),
            store,
            lease_path,
            provider_identity_id,
            lease,
        })
    }

    impl OdinWorld {
        fn pass(&mut self) -> Result<bool> {
            serving_pass(&self.state, &mut self.server, &mut self.timers)
        }

        /// Replace the lease under Odin with a later epoch. Odin holds a shared
        /// lock on the lease's lifetime lock, which is what stops Idunn from
        /// writing the lease under it; the test swaps the file underneath.
        fn swap_lease(&self) -> Result<()> {
            let mut replaced = self.lease.clone();
            replaced.lease_epoch += 1;
            let scratch = self.lease_path.with_file_name("replacement-lease.cc");
            write_single_record(&scratch, lease_envelope(&replaced)?)?;
            std::fs::copy(&scratch, &self.lease_path)?;
            Ok(())
        }

        /// Add records to Idunn's projection as Idunn would publish them.
        fn append_projection(&self, added: Vec<CultCacheEnvelope>) -> Result<()> {
            self.tamper_projection(|mut entries| {
                entries.extend(added);
                entries
            })
        }

        /// Rewrite Odin's own store as `change` sees it, in one exchange.
        fn tamper_store(
            &self,
            change: impl FnOnce(Vec<CultCacheEnvelope>) -> Vec<CultCacheEnvelope>,
        ) -> Result<()> {
            let store = SingleFileMessagePackBackingStore::new(&self.store);
            let current = store.pull_all_read_only_snapshot()?;
            let next = change(current.clone());
            ensure!(
                store.compare_exchange_snapshot(&current, &next)?,
                "test store CAS failed"
            );
            Ok(())
        }

        /// Rewrite Idunn's projection as `change` sees it, in one exchange.
        fn tamper_projection(
            &self,
            change: impl FnOnce(Vec<CultCacheEnvelope>) -> Vec<CultCacheEnvelope>,
        ) -> Result<()> {
            let path = self.state.borrow().options.idunn_projection.clone();
            let store = SingleFileMessagePackBackingStore::new(path);
            let current = store.pull_all_read_only_snapshot()?;
            let next = change(current.clone());
            ensure!(
                store.compare_exchange_snapshot(&current, &next)?,
                "test projection CAS failed"
            );
            Ok(())
        }

        /// The whole catalog, as a Verse peer reading it would get it.
        fn catalog(&self) -> Result<Vec<CultNetRawDocumentRecord>> {
            self.state.borrow_mut().raw_snapshot(&CultMeshRudpSnapshotQuery {
                session: cultmesh_rs::CultMeshRudpSessionKey {
                    remote_addr: "127.0.0.1:1".parse()?,
                    connection_id: 7,
                },
                message_id: "catalog".into(),
                requested_at_unix_millis: 1,
                schema_ids: None,
                record_keys: None,
            })
        }

        fn stored_keys(&self, record_type: &str) -> Result<Vec<String>> {
            Ok(SingleFileMessagePackBackingStore::new(&self.store)
                .pull_all_read_only_snapshot()?
                .into_iter()
                .filter(|entry| entry.r#type == record_type)
                .map(|entry| entry.key)
                .collect())
        }

        /// Odin's own publisher sequence as it is durably stored.
        fn stored_sequence(&self) -> Result<u64> {
            let pk = self
                .state
                .borrow()
                .authority_material
                .provider_signer
                .entry()
                .public_key
                .clone();
            prior_self_publisher_sequence(&self.store, &self.provider_identity_id, &pk)
        }

        /// Run a peer on its own thread while Odin polls its socket, and nothing
        /// else. The timed work of a pass (refresh and heartbeat, both fsync-heavy)
        /// would leave the peers waiting past their connect deadline on a loaded
        /// host; the tests take the timed passes themselves afterwards.
        fn serve_while<T: Send + 'static>(
            &mut self,
            peer: impl FnOnce() -> T + Send + 'static,
        ) -> Result<T> {
            let peer = thread::spawn(peer);
            while !peer.is_finished() {
                if !poll_server(
                    &self.state,
                    &mut self.server,
                    &mut self.timers.poll_failing_since,
                )? {
                    thread::sleep(IDLE_POLL_INTERVAL);
                }
            }
            Ok(peer.join().expect("peer thread panicked"))
        }
    }

    const PEER_CONNECTION_BASE: u32 = 0x7000_0000;

    /// A publisher the way Ghostlight and CodexConnector behave: connect,
    /// optionally put one message, never Disconnect.
    fn lingering_peer(
        target: SocketAddr,
        connection_id: u32,
        message: Option<CultNetMessage>,
    ) -> Result<()> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut transport = CultNetRudpSocketTransportConnection::new(
            CultNetRudpSocketTransportOptions::client("test-peer", socket, target, connection_id),
        )?;
        transport.connect(Vec::new())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !transport.connected() {
            let _ = transport.receive_once()?;
            transport.poll_resends()?;
            ensure!(Instant::now() < deadline, "timed out connecting");
        }
        if let Some(message) = message {
            let receipt = transport.send_reliable(
                "schema",
                encode_cultnet_message_to_vec(&message, CultNetWireContract::CultNetSchemaV0)?,
            )?;
            let deadline = Instant::now() + Duration::from_millis(1500);
            while transport.reliable_send_status(&receipt) == CultNetRudpReliableSendStatus::Pending
                && Instant::now() < deadline
            {
                let _ = transport.receive_once()?;
                transport.poll_resends()?;
            }
        }
        Ok(())
    }

    /// A receipt-capable publisher: says hello with both receipt frames, puts
    /// each document under its own id, and returns the schema frames Odin
    /// answers with (its hello first, then one answer per put).
    fn receipt_peer(
        target: SocketAddr,
        connection_id: u32,
        puts: Vec<(&'static str, &'static str, &'static str)>,
    ) -> Result<Vec<CultNetMessage>> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut transport = CultNetRudpSocketTransportConnection::new(
            CultNetRudpSocketTransportOptions::client("receipt-peer", socket, target, connection_id),
        )?;
        transport.connect(Vec::new())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !transport.connected() {
            let _ = transport.receive_once()?;
            transport.poll_resends()?;
            ensure!(Instant::now() < deadline, "timed out connecting");
        }
        let mut send = |message: CultNetMessage| -> Result<()> {
            transport.send_reliable(
                "schema",
                encode_cultnet_message_to_vec(&message, CultNetWireContract::CultNetSchemaV0)?,
            )?;
            Ok(())
        };
        send(CultNetMessage::Hello {
            runtime_id: "receipt-peer".into(),
            runtime_kind: "test".into(),
            agent_id: None,
            role: None,
            display_name: None,
            supported_document_types: None,
            supported_mutation_contracts: None,
            supported_message_versions: Some(vec![
                "cultnet.write_admitted.v0".into(),
                "cultnet.error.v1".into(),
            ]),
            transport_profiles: None,
            supports_schema_catalog: None,
        })?;
        for (id, schema, key) in &puts {
            send(CultNetMessage::DocumentPutRaw {
                message_id: (*id).into(),
                document: CultNetRawDocumentRecord {
                    schema_id: (*schema).into(),
                    record_key: (*key).into(),
                    stored_at: rfc3339_millis(unix_millis()?)?,
                    payload_encoding: CultNetRawPayloadEncoding::Messagepack,
                    payload: vec![1],
                    source_runtime_id: None,
                    source_agent_id: None,
                    source_role: None,
                    tags: None,
                },
            })?;
        }
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while frames.len() < puts.len() + 1 && Instant::now() < deadline {
            if let Some(frame) = transport.receive_once()?
                && frame.channel_id == "schema"
            {
                frames.push(cultnet_rs::decode_cultnet_message_from_slice(
                    &frame.payload,
                    CultNetWireContract::CultNetSchemaV0,
                )?);
            }
            transport.poll_resends()?;
        }
        Ok(frames)
    }

    /// The CultNet write receipt through Odin's own sink and server: an
    /// admitted put is answered `write_admitted` carrying its id, and a put the
    /// sink refuses is answered `error.v1` carrying its id, never dropped.
    #[test]
    fn a_receipt_peer_is_told_admitted_or_refused_for_each_put_by_id() -> Result<()> {
        let mut odin = activated_odin()?;
        let target = odin.server.local_addr()?;
        let frames = odin.serve_while(move || {
            receipt_peer(
                target,
                PEER_CONNECTION_BASE + 2,
                vec![
                    ("ok-1", "ghostlight.doc.v1", "doc-1"),
                    ("refused-1", "odin.topology_publisher_watermark.v1", TARGET),
                ],
            )
        })??;
        assert_eq!(frames.len(), 3, "hello and one answer per put: {frames:?}");
        assert!(matches!(&frames[0], CultNetMessage::Hello { .. }));
        assert_eq!(
            frames[1],
            CultNetMessage::WriteAdmitted {
                message_id: "ok-1".into(),
                operation: "put".into(),
                schema_id: "ghostlight.doc.v1".into(),
                record_key: "doc-1".into(),
            }
        );
        let CultNetMessage::ErrorV1 { message_id, .. } = &frames[2] else {
            panic!("a refused put must be answered error.v1: {:?}", frames[2]);
        };
        assert_eq!(message_id.as_deref(), Some("refused-1"));
        assert_eq!(odin.server.session_count(), 1, "the refusal kept the session");
        let stored: BTreeSet<String> = SingleFileMessagePackBackingStore::new(&odin.store)
            .pull_all_read_only_snapshot()?
            .into_iter()
            .map(|entry| entry.key)
            .collect();
        assert!(stored.contains("doc-1"), "the admitted put is stored");
        Ok(())
    }

    /// Soul's 70-lingering-session probe: with the server's session table
    /// full of publishers that never Disconnect, Odin's own heartbeat still
    /// lands. The table is Odin's own production server bound to the candidate
    /// socket, so a self-publication that went over RUDP would find it full.
    #[test]
    fn self_presence_lands_while_lingering_publishers_hold_every_session() -> Result<()> {
        // Sessions do not idle out in this world. The property is that the
        // heartbeat lands while the table is full, and the fsync-bound passes
        // it takes can outlast the default 30 s idle timeout on a saturated
        // disk (Yggdrasil, 2026-09-30: the first pass alone took 20 s, and
        // 20 of the 64 sessions had expired by the last assertion), which
        // ends the sessions the test is holding rather than testing anything.
        let mut odin = activated_odin_serving(CultMeshRudpDocumentServerOptions {
            session_idle_timeout: Duration::from_secs(3600),
            ..CultMeshRudpDocumentServerOptions::default()
        })?;
        let target = odin.server.local_addr()?;
        // Peers arrive until 64 are admitted, then one more is refused. A peer
        // that times out under load is retried as a new one: the property is a
        // full table, not that no packet is ever late. Refused peers wait out
        // their whole connect deadline, so only one is tried.
        let (admitted, overflow_admitted) = odin.serve_while(move || {
            let (mut admitted, mut next) = (0, 0);
            while admitted < 64 && next < 96 {
                match lingering_peer(target, PEER_CONNECTION_BASE + next, None) {
                    Ok(()) => admitted += 1,
                    Err(error) => eprintln!("peer {next} was not admitted: {error:#}"),
                }
                next += 1;
            }
            let overflow = lingering_peer(target, PEER_CONNECTION_BASE + next, None).is_ok();
            (admitted, overflow)
        })?;
        assert_eq!(admitted, 64, "the default session table is 64 wide");
        assert!(!overflow_admitted, "the 65th publisher is refused");
        assert_eq!(odin.server.session_count(), 64, "the table is full");

        // The first timed pass, with the table already full, publishes once.
        odin.pass()?;
        let before = odin.stored_sequence()?;
        for _ in 0..5 {
            odin.timers.last_heartbeat = None;
            odin.pass()?;
        }
        assert_eq!(
            odin.stored_sequence()?,
            before + 5,
            "each heartbeat is admitted into Odin's store"
        );
        assert_eq!(odin.server.session_count(), 64);
        Ok(())
    }

    /// A publication or refresh that fails is logged and retried; it never
    /// ends Odin, and the next attempt lands once the fault clears.
    #[test]
    fn a_failed_self_publication_or_refresh_does_not_end_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        assert!(odin.stored_sequence()? > 0, "the first pass publishes");

        std::fs::write(&odin.store, b"not a cultcache store")?;
        assert!(
            odin.state
                .borrow_mut()
                .publish_self_presence("probe")
                .is_err(),
            "the injected fault must actually fail the publication"
        );
        odin.timers = ServingTimers::default();
        odin.pass()?;
        let suppressed = |odin: &OdinWorld| odin.state.borrow().log_gate.borrow().suppressed_total;
        assert_eq!(suppressed(&odin), 0, "each distinct failure is logged");

        // The same faults on later passes are counted, not printed again.
        for repeat in 1..=3 {
            odin.timers = ServingTimers::default();
            odin.pass()?;
            assert!(
                suppressed(&odin) >= repeat,
                "pass {repeat} repeated a logged failure"
            );
        }

        std::fs::remove_file(&odin.store)?;
        odin.timers = ServingTimers::default();
        odin.pass()?;
        assert!(
            odin.stored_sequence()? > 0,
            "the publication after the fault clears lands"
        );
        Ok(())
    }

    /// Losing the write lease is the one condition that ends the serving loop.
    #[test]
    fn losing_the_write_lease_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;

        odin.swap_lease()?;
        odin.timers = ServingTimers::default();
        let error = odin.pass().unwrap_err();
        assert!(
            error.downcast_ref::<WriteLeaseLost>().is_some(),
            "{error:#}"
        );

        std::fs::remove_file(&odin.lease_path)?;
        odin.timers = ServingTimers::default();
        let error = odin.pass().unwrap_err();
        assert!(
            error.downcast_ref::<WriteLeaseLost>().is_some(),
            "{error:#}"
        );
        Ok(())
    }

    /// The heartbeat and the refresh each check the lease themselves: with only
    /// one of them due, a swapped lease still ends Odin.
    #[test]
    fn each_timer_checks_the_write_lease_itself() -> Result<()> {
        for heartbeat_due in [true, false] {
            let mut odin = activated_odin()?;
            odin.pass()?;
            odin.swap_lease()?;
            odin.timers = ServingTimers::default();
            if heartbeat_due {
                odin.timers.last_projection_refresh = Some(Instant::now());
            } else {
                odin.timers.last_heartbeat = Some(Instant::now());
            }
            let error = odin.pass().unwrap_err();
            assert!(
                error.downcast_ref::<WriteLeaseLost>().is_some(),
                "heartbeat_due={heartbeat_due}: {error:#}"
            );
        }
        Ok(())
    }

    /// A lease Odin cannot read is a lease it cannot show it still holds, so
    /// it is lost, not a transient fault to retry.
    #[test]
    fn an_unreadable_write_lease_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        std::fs::write(&odin.lease_path, b"not a cultcache store")?;
        odin.timers = ServingTimers::default();
        let error = odin.pass().unwrap_err();
        assert!(
            error.downcast_ref::<WriteLeaseLost>().is_some(),
            "{error:#}"
        );
        Ok(())
    }

    /// Soul's ghost probe: one Expected that will not decode is that
    /// incarnation's own failure. The other incarnations still refresh, and
    /// the catalog still serves.
    #[test]
    fn one_undecodable_incarnation_leaves_the_others_and_the_catalog_readable() -> Result<()> {
        let mut odin = activated_odin()?;
        let mut candidate = odin.state.borrow().authority_material.expected.clone();
        candidate.target = "sibling".into();
        candidate.validate()?;
        let candidate_key = IncarnationRef::of(&candidate)?.key();
        // "aaghost" sorts before "odin", so a refresh that stops at its first
        // failure never reaches the good incarnations.
        let ghost_key = IncarnationRef::new("aaghost", digest('a')).key();
        odin.append_projection(vec![
            CultCacheEnvelope {
                key: ghost_key,
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: vec![0xc1, 0x00],
                stored_at: rfc3339_millis(unix_millis()?)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            },
            CultCacheEnvelope {
                key: candidate_key.clone(),
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: candidate.canonical_bytes()?,
                stored_at: rfc3339_millis(unix_millis()?)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            },
        ])?;
        assert!(
            !odin
                .stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?
                .contains(&candidate_key)
        );

        // A catalog read serves what is stored; refreshing is the timer's.
        odin.catalog()?;
        assert!(
            !odin
                .stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?
                .contains(&candidate_key),
            "a read does not refresh"
        );

        odin.pass()?;
        assert!(
            odin.stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?
                .contains(&candidate_key),
            "the good incarnation was refreshed past the ghost"
        );

        // The catalog serves past the ghost; correlations are not part of it.
        let catalog = odin.catalog()?;
        assert_eq!(
            documents_of(&catalog, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA),
            1
        );
        Ok(())
    }

    fn assert_refused(error: &anyhow::Error) {
        assert!(
            error.downcast_ref::<PresenceAuthorityRefused>().is_some(),
            "{error:#}"
        );
    }

    /// Temporary rule (see `survive`): a self-presence Odin's authority will
    /// never admit ends Odin. With no current activation Idunn projects, there
    /// is no verifiable authority.
    #[test]
    fn a_projection_without_authority_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        odin.tamper_projection(|entries| {
            entries
                .into_iter()
                .filter(|entry| entry.r#type != IdunnRuntimeActivationRecord::TYPE)
                .collect()
        })?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    /// Idunn's activation of Odin carries a signature Idunn's anchor does not
    /// verify: the authority cannot be verified.
    #[test]
    fn an_activation_that_does_not_verify_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        odin.tamper_projection(|entries| {
            entries
                .into_iter()
                .map(|mut entry| {
                    if entry.r#type == IdunnRuntimeActivationRecord::TYPE {
                        let mut activation =
                            IdunnRuntimeActivationRecord::decode_canonical(&entry.payload)
                                .unwrap();
                        activation.signature[0] ^= 1;
                        entry.payload = activation.canonical_bytes().unwrap();
                    }
                    entry
                })
                .collect()
        })?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    /// The projected provider anchor names Odin's signer identity but carries
    /// a key that identity does not derive from: the authority cannot verify.
    #[test]
    fn a_signer_that_does_not_match_the_anchor_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        odin.tamper_projection(|entries| {
            entries
                .into_iter()
                .map(|mut entry| {
                    if entry.r#type == GameCultServiceTrustAnchorRecord::TYPE {
                        let mut anchor: GameCultServiceTrustAnchorRecord =
                            rmp_serde::from_slice(&entry.payload).unwrap();
                        anchor.signer_public_key = vec![7; 32];
                        entry.payload = rmp_serde::to_vec(&anchor).unwrap();
                    }
                    entry
                })
                .collect()
        })?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());

        // The other way round: the authority is sound, but the key Odin signs
        // with is not the Expected signer.
        let mut odin = activated_odin()?;
        odin.pass()?;
        let other = odin._temp.path().join("other-provider.cc");
        odin.state.borrow_mut().authority_material.provider_signer =
            enroll_service_identity_at::<GameCultProviderHealthIdentity>(&other)?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    /// A stored presence of Odin's own activation that no longer authenticates
    /// makes its publisher sequence unknowable; the claim is refused, closed.
    #[test]
    fn a_stored_presence_that_no_longer_authenticates_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        // Received two minutes after it was observed: outside the trusted window.
        let late = rfc3339_millis(unix_millis()? + 120_000)?;
        odin.tamper_store(|entries| {
            entries
                .into_iter()
                .map(|mut entry| {
                    if entry.r#type == GameCultRuntimePresenceHealthRecord::TYPE {
                        entry.stored_at = late.clone();
                    }
                    entry
                })
                .collect()
        })?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    fn generic_document() -> Result<CultCacheEnvelope> {
        Ok(CultCacheEnvelope {
            key: "doc-1".into(),
            r#type: "ghostlight.doc".into(),
            payload: vec![1],
            stored_at: rfc3339_millis(unix_millis()?)?,
            schema_id: Some("ghostlight.doc.v1".into()),
        })
    }

    fn documents_of(documents: &[CultNetRawDocumentRecord], schema: &str) -> usize {
        documents
            .iter()
            .filter(|document| document.schema_id == schema)
            .count()
    }

    /// A candidate incarnation of Odin, as Idunn projects it beside the
    /// incumbent for the whole deploy window.
    fn project_candidate_incarnation(odin: &OdinWorld) -> Result<IncarnationRef> {
        let mut candidate = odin.state.borrow().authority_material.expected.clone();
        candidate.incarnation_id = "odin/generation-2".into();
        candidate.sealed_release_id = digest('9');
        candidate.validate()?;
        let incarnation = IncarnationRef::of(&candidate)?;
        odin.append_projection(vec![CultCacheEnvelope {
            key: incarnation.key(),
            r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
            payload: candidate.canonical_bytes()?,
            stored_at: rfc3339_millis(unix_millis()?)?,
            schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
        }])?;
        Ok(incarnation)
    }

    /// Idunn projects the incumbent and the candidate of a target for the whole
    /// deploy window, and Odin writes a correlation for each. The catalog does
    /// not serve correlations, so two of one target cannot collide in it, and
    /// the presence queries every consumer makes are unaffected.
    #[test]
    fn two_incarnations_of_one_target_leave_the_catalog_readable() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let candidate = project_candidate_incarnation(&odin)?;
        odin.timers = ServingTimers::default();
        odin.pass()?;

        // Idunn reads the correlations from the store, one per incarnation.
        let keys = odin.stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?;
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(keys.contains(&candidate.key()));

        let catalog = odin.catalog()?;
        assert_eq!(
            documents_of(&catalog, ODIN_RUNTIME_TOPOLOGY_CORRELATION_SCHEMA),
            0
        );
        assert_eq!(
            documents_of(&catalog, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA),
            1
        );
        let presence_only = odin
            .state
            .borrow_mut()
            .raw_snapshot(&CultMeshRudpSnapshotQuery {
                session: cultmesh_rs::CultMeshRudpSessionKey {
                    remote_addr: "127.0.0.1:1".parse()?,
                    connection_id: 7,
                },
                message_id: "presence-only".into(),
                requested_at_unix_millis: 1,
                schema_ids: Some(vec![GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()]),
                record_keys: None,
            })?;
        assert_eq!(presence_only.len(), 1);
        Ok(())
    }

    /// One record that does not decode is skipped where it is met: the catalog
    /// still serves everything else, and startup still finds Odin's sequence.
    #[test]
    fn records_that_do_not_decode_never_stop_the_catalog_or_startup() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let before = odin.stored_sequence()?;
        assert!(before > 0);
        let stamp = rfc3339_millis(unix_millis()?)?;
        let own_signer = odin.provider_identity_id.clone();
        odin.tamper_store(|mut entries| {
            for key in [
                "ghost".to_owned(),
                format!("{TARGET}@{}/{own_signer}", digest('c')),
            ] {
                entries.push(CultCacheEnvelope {
                    key,
                    r#type: GameCultRuntimePresenceHealthRecord::TYPE.into(),
                    payload: vec![0xc1],
                    stored_at: stamp.clone(),
                    schema_id: Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
                });
            }
            entries.push(generic_document().unwrap());
            entries
        })?;

        let catalog = odin.catalog()?;
        assert_eq!(
            documents_of(&catalog, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA),
            1,
            "Odin's own presence is served"
        );
        assert_eq!(documents_of(&catalog, "ghostlight.doc.v1"), 1);
        assert_eq!(
            odin.stored_sequence()?,
            before,
            "the undecodable presences do not change the sequence Odin continues from"
        );
        Ok(())
    }

    /// A presence whose incarnation's projection cannot be read is skipped as
    /// that record's failure; the rest of the catalog is still served.
    #[test]
    fn a_presence_whose_projection_cannot_be_read_is_skipped_not_fatal() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        odin.tamper_store(|mut entries| {
            entries.push(generic_document().unwrap());
            entries
        })?;
        odin.tamper_projection(|entries| {
            entries
                .into_iter()
                .map(|mut entry| {
                    if entry.r#type == GameCultServiceTrustAnchorRecord::TYPE {
                        entry.payload = vec![0xc1];
                    }
                    entry
                })
                .collect()
        })?;
        let catalog = odin.catalog()?;
        assert_eq!(documents_of(&catalog, "ghostlight.doc.v1"), 1);
        assert_eq!(
            documents_of(&catalog, GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA),
            0,
            "the presence whose projection cannot be read is skipped"
        );
        Ok(())
    }

    /// Every failure to establish Odin's OWN authority ends Odin (temporary
    /// rule, see `survive`), whatever shape the failure takes: an anchor that
    /// does not decode or names another schema, an Expected Idunn no longer
    /// projects, an activation or lease that does not decode.
    #[test]
    fn every_failure_to_establish_its_own_authority_ends_odin() -> Result<()> {
        type Tamper = fn(CultCacheEnvelope) -> Option<CultCacheEnvelope>;
        let cases: [(&str, Tamper); 5] = [
            ("anchor does not decode", |mut entry| {
                if entry.r#type == GameCultServiceTrustAnchorRecord::TYPE {
                    entry.payload = vec![0xc1];
                }
                Some(entry)
            }),
            ("anchor names another schema", |mut entry| {
                if entry.r#type == GameCultServiceTrustAnchorRecord::TYPE {
                    entry.schema_id = Some("gamecult.service_trust_anchor.v99".into());
                }
                Some(entry)
            }),
            ("activation does not decode", |mut entry| {
                if entry.r#type == IdunnRuntimeActivationRecord::TYPE {
                    entry.payload = vec![0xc1];
                }
                Some(entry)
            }),
            ("lease does not decode", |mut entry| {
                if entry.r#type == IdunnProcessWriteLeaseRecord::TYPE {
                    entry.payload = vec![0xc1];
                }
                Some(entry)
            }),
            ("Expected is no longer projected", |entry| {
                (entry.r#type != IdunnExpectedIncarnationRecord::TYPE).then_some(entry)
            }),
        ];
        for (name, tamper) in cases {
            let mut odin = activated_odin()?;
            odin.pass()?;
            let before = odin.stored_sequence()?;
            odin.tamper_projection(|entries| entries.into_iter().filter_map(tamper).collect())?;
            for _ in 0..3 {
                odin.timers = ServingTimers::default();
                let error = odin
                    .pass()
                    .expect_err(&format!("{name}: Odin must not serve a frozen presence"));
                assert!(
                    error.downcast_ref::<PresenceAuthorityRefused>().is_some(),
                    "{name}: {error:#}"
                );
            }
            assert_eq!(odin.stored_sequence()?, before, "{name}");
        }
        Ok(())
    }

    /// Another target's broken records are that target's fault: Odin keeps
    /// serving, and the failing refresh is logged once, not on every pass.
    #[test]
    fn another_targets_broken_authority_never_ends_odin_and_logs_once() -> Result<()> {
        let mut odin = activated_odin()?;
        let mut sibling = odin.state.borrow().authority_material.expected.clone();
        sibling.target = "sibling".into();
        sibling.validate()?;
        odin.append_projection(vec![
            CultCacheEnvelope {
                key: IncarnationRef::of(&sibling)?.key(),
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: sibling.canonical_bytes()?,
                stored_at: rfc3339_millis(unix_millis()?)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            },
            CultCacheEnvelope {
                key: "root/sibling/runtime-presence".into(),
                r#type: GameCultServiceTrustAnchorRecord::TYPE.into(),
                payload: vec![0xc1],
                stored_at: rfc3339_millis(unix_millis()?)?,
                schema_id: Some(GAMECULT_SERVICE_TRUST_ANCHOR_SCHEMA.into()),
            },
        ])?;
        let suppressed = |odin: &OdinWorld| odin.state.borrow().log_gate.borrow().suppressed_total;

        odin.pass()?;
        assert_eq!(suppressed(&odin), 0, "the first failure is logged");
        for repeat in 1..=3 {
            odin.timers = ServingTimers::default();
            odin.pass()?;
            assert_eq!(suppressed(&odin), repeat, "a repeat is not logged again");
        }
        Ok(())
    }

    #[test]
    fn a_repeating_line_is_logged_once_per_interval_or_when_it_changes() {
        let mut gate = LogGate::default();
        let start = Instant::now();
        assert_eq!(gate.admit("s", "m", start), Some(0));
        assert_eq!(
            gate.admit(
                "s",
                "m",
                start + REPEATED_LOG_INTERVAL - Duration::from_millis(1)
            ),
            None
        );
        // A changed message is a new line, and reports what it swallowed.
        let later = start + Duration::from_secs(1);
        assert_eq!(gate.admit("s", "other", later), Some(1));
        // Subjects are independent.
        assert_eq!(gate.admit("t", "other", later), Some(0));
        // The interval is measured from the last line written.
        assert_eq!(
            gate.admit("s", "other", later + REPEATED_LOG_INTERVAL),
            Some(0)
        );
        assert_eq!(gate.suppressed_total, 1);

        for index in 0..=2 * MAX_LOG_SUBJECTS {
            gate.admit(&format!("subject-{index}"), "m", later);
        }
        assert!(gate.seen.len() <= MAX_LOG_SUBJECTS);
    }

    /// An application rejection ends only the offending peer's session, and a
    /// stray datagram is dropped; neither ends Odin's serving loop.
    #[test]
    fn an_application_rejection_or_a_stray_packet_does_not_end_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        let target = odin.server.local_addr()?;
        let not_a_presence = CultNetMessage::DocumentPutRaw {
            message_id: "rejected".into(),
            document: CultNetRawDocumentRecord {
                schema_id: GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into(),
                record_key: "ghostlight".into(),
                stored_at: rfc3339_millis(unix_millis()?)?,
                payload_encoding: CultNetRawPayloadEncoding::Messagepack,
                payload: vec![0xc1],
                source_runtime_id: None,
                source_agent_id: None,
                source_role: None,
                tags: None,
            },
        };
        odin.serve_while(move || {
            lingering_peer(target, PEER_CONNECTION_BASE, Some(not_a_presence))
        })??;
        assert_eq!(
            odin.server.session_count(),
            0,
            "the rejection ended the offending session"
        );

        UdpSocket::bind("127.0.0.1:0")?.send_to(b"junk", target)?;
        for _ in 0..50 {
            odin.pass()?;
            thread::sleep(IDLE_POLL_INTERVAL);
        }
        assert!(odin.server.packets_dropped() >= 1);

        odin.serve_while(move || lingering_peer(target, PEER_CONNECTION_BASE + 1, None))??;
        assert_eq!(odin.server.session_count(), 1, "Odin still admits peers");
        Ok(())
    }

    /// A provider put, as the server hands it to the sink.
    fn provider_put(
        odin: &OdinWorld,
        schema: &str,
        key: &str,
        payload: Vec<u8>,
    ) -> Result<()> {
        odin.state
            .borrow_mut()
            .accept_raw_document(CultMeshRudpRawDocumentReceipt {
                session: cultmesh_rs::CultMeshRudpSessionKey {
                    remote_addr: "127.0.0.1:1".parse()?,
                    connection_id: 7,
                },
                message_id: "put".into(),
                transport_sequence: 1,
                received_at_unix_millis: unix_millis()?,
                document: CultNetRawDocumentRecord {
                    schema_id: schema.into(),
                    record_key: key.into(),
                    stored_at: rfc3339_millis(unix_millis()?)?,
                    payload_encoding: CultNetRawPayloadEncoding::Messagepack,
                    payload,
                    source_runtime_id: None,
                    source_agent_id: None,
                    source_role: None,
                    tags: None,
                },
            })
    }

    /// Soul's probe P-B: a peer that puts a document of Odin's own kind (the
    /// publisher watermark, keyed by Odin's target, holding the largest
    /// sequence) would freeze every later heartbeat and survive restarts. Odin
    /// accepts only the namespaces providers publish in, so every record Odin
    /// or Idunn owns is refused, and presence keeps advancing.
    #[test]
    fn a_peer_cannot_write_a_record_odin_owns_and_presence_keeps_advancing() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let before = odin.stored_sequence()?;
        let stored_before =
            SingleFileMessagePackBackingStore::new(&odin.store).pull_all_read_only_snapshot()?;

        // Every kind Odin itself stored (its watermark and correlations, found
        // rather than named), and the kinds Idunn projects to it.
        let mut owned: BTreeSet<(String, String)> = stored_before
            .iter()
            .filter(|entry| entry.r#type != GameCultRuntimePresenceHealthRecord::TYPE)
            .map(|entry| (entry.r#type.clone(), entry.key.clone()))
            .collect();
        for kind in [
            IdunnExpectedIncarnationRecord::TYPE,
            IdunnRuntimeActivationRecord::TYPE,
            IdunnProcessWriteLeaseRecord::TYPE,
            GameCultServiceTrustAnchorRecord::TYPE,
            "odin.topology_publisher_watermark",
            "odin.interface_layout",
        ] {
            owned.insert((kind.into(), TARGET.into()));
        }
        assert!(
            owned
                .iter()
                .any(|(kind, _)| kind == OdinRuntimeTopologyCorrelationRecord::TYPE),
            "the store holds Odin's own records: {owned:?}"
        );
        for (kind, key) in &owned {
            let refused = provider_put(
                &odin,
                &format!("{kind}.v1"),
                key,
                rmp_serde::to_vec(&(format!("{kind}.v1"), TARGET, u64::MAX))?,
            )
            .expect_err(&format!("{kind} must be refused"));
            assert!(format!("{refused:#}").contains("accepts no"), "{refused:#}");
        }
        assert_eq!(
            SingleFileMessagePackBackingStore::new(&odin.store).pull_all_read_only_snapshot()?,
            stored_before,
            "no refused put touched the store"
        );

        odin.timers = ServingTimers::default();
        odin.pass()?;
        assert_eq!(
            odin.stored_sequence()?,
            before + 1,
            "Odin's own presence still advances"
        );
        Ok(())
    }

    /// The same rule read the other way: the catalog serves a provider's
    /// document and Odin's presence, and nothing else Odin holds.
    #[test]
    fn the_catalog_serves_provider_documents_and_presence_only() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        provider_put(&odin, "ghostlight.doc.v1", "doc-1", vec![1])?;
        let stored: BTreeSet<String> =
            SingleFileMessagePackBackingStore::new(&odin.store)
                .pull_all_read_only_snapshot()?
                .into_iter()
                .map(|entry| entry.r#type)
                .collect();
        assert!(
            stored.len() >= 4,
            "Odin's store holds more than what it serves: {stored:?}"
        );

        let served: BTreeSet<String> = odin
            .catalog()?
            .into_iter()
            .map(|document| document.schema_id)
            .collect();
        assert_eq!(
            served,
            BTreeSet::from([
                GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.to_owned(),
                "ghostlight.doc.v1".to_owned()
            ])
        );
        Ok(())
    }

    #[test]
    fn provider_namespaces_match_whole_segments() {
        for accepted in ["ghostlight.doc", "heimdall.command_boundary", "gamecult.eve.command", "gamecult.media_stream_request"] {
            assert!(is_peer_document_type(accepted), "{accepted}");
        }
        for refused in [
            "ghostlightx.doc",
            "ghostlight",
            "gamecult.eve",
            "gamecult.runtime_presence_health",
            "gamecult.service_trust_anchor",
            "odin.topology_publisher_watermark",
            "idunn.process_write_lease",
        ] {
            assert!(!is_peer_document_type(refused), "{refused}");
        }
    }

    /// One real schema id per namespace, each taken from its publisher (see
    /// `PEER_DOCUMENT_NAMESPACES`): Odin accepts the put and the catalog serves
    /// it. Soul's probe P1-A is the media pair, which Muninn and Ratatoskr
    /// exchange through Odin.
    #[test]
    fn every_publisher_schema_is_accepted_and_served() -> Result<()> {
        const PUBLISHED: &[&str] = &[
            "ghostlight.schema_catalog.v1",
            "heimdall.command_boundary.v1",
            "muninn.obs_stream_catalog.v1",
            "sleipnir.input_mapping.v1",
            "gamecult.eve.provider_advertisement.v1",
            "gamecult.eve.surface.v1",
            "gamecult.eve.surface_state.v1",
            "gamecult.eve.plugin_advertisement.v1",
            "gamecult.model.atlas_publication.v0",
            "gamecult.aetheria.asset_manifest.v1",
            "gamecult.media_stream_advertisement.v1",
            "gamecult.media_stream_request.v1",
        ];
        let odin = activated_odin()?;
        for schema in PUBLISHED {
            provider_put(&odin, schema, "key", vec![1])?;
        }
        let served: BTreeSet<String> = odin
            .catalog()?
            .into_iter()
            .map(|document| document.schema_id)
            .collect();
        for schema in PUBLISHED {
            assert!(served.contains(*schema), "{schema} is not served");
        }
        Ok(())
    }

    /// Namespaces no source publishes to Odin are refused, and a lookalike of
    /// the media types is not the media types.
    #[test]
    fn unpublished_namespaces_are_refused() -> Result<()> {
        let odin = activated_odin()?;
        for schema in [
            "mimir.doc.v1",
            "streampixels.doc.v1",
            "vili.doc.v1",
            "gamecult.loki.doc.v1",
            "gamecult.media.doc.v1",
            "gamecult.media_stream_advertisement_x.v1",
        ] {
            assert!(
                provider_put(&odin, schema, "key", vec![1]).is_err(),
                "{schema}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_the_write_lease_is_fatal_in_the_serving_loop() -> Result<()> {
        let odin = activated_odin()?;
        let state = odin.state.borrow();
        assert_eq!(survive(&state, "x", Ok(3))?, Some(3));
        assert_eq!(
            survive::<()>(&state, "x", Err(anyhow::anyhow!("io")))?,
            None
        );
        let lost = anyhow::Error::new(WriteLeaseLost("gone".into())).context("refreshing");
        assert!(survive::<()>(&state, "x", Err(lost)).is_err());
        Ok(())
    }

    /// A failure of the projection file read (permission denied, not found,
    /// interrupted) says nothing about what Idunn published: it is retried. A
    /// record the reader could not decode or validate is Odin's own authority
    /// failing, and stays fatal even when the decoder wraps an I/O error.
    #[test]
    fn a_projection_read_failure_is_retried_a_decode_failure_is_not() -> Result<()> {
        let odin = activated_odin()?;
        let state = odin.state.borrow();
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::Interrupted,
        ] {
            let read = anyhow::Error::new(std::io::Error::from(kind))
                .context("failed to read")
                .context(ProjectionUnreadable);
            assert_eq!(
                survive::<()>(&state, "projection", Err(own_projection_failure(read)))?,
                None,
                "{kind:?}"
            );
        }
        let undecodable = anyhow::anyhow!("failed to decode MessagePack: invalid marker");
        assert_refused(
            &survive::<()>(&state, "projection", Err(own_projection_failure(undecodable)))
                .unwrap_err(),
        );
        // A decoder that wraps an I/O error (MessagePack does, for a record
        // that ends early) is still a decode failure.
        let wrapped = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
            .context("failed to decode Expected");
        assert_refused(
            &survive::<()>(&state, "projection", Err(own_projection_failure(wrapped)))
                .unwrap_err(),
        );
        Ok(())
    }

    /// Odin's own Expected record cut short by one byte is undecodable, so
    /// Odin ends, though the decoder's error wraps an unexpected end of file.
    #[test]
    fn a_truncated_own_expected_record_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        odin.tamper_projection(|mut entries| {
            for entry in &mut entries {
                if entry.r#type == IdunnExpectedIncarnationRecord::TYPE {
                    entry.payload.pop();
                }
            }
            entries
        })?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    /// A projection store cut short on disk is a decode failure of the file's
    /// content, not a read failure of the file.
    #[test]
    fn a_truncated_projection_store_ends_odin() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let projection = odin.state.borrow().options.idunn_projection.clone();
        let mut bytes = std::fs::read(&projection)?;
        bytes.pop();
        std::fs::write(&projection, bytes)?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    /// The same rule through the serving loop: with Idunn's projection file
    /// gone Odin keeps serving and publishes again once it is back; with a
    /// projection that does not decode it ends.
    #[test]
    fn a_missing_projection_file_is_retried_by_the_serving_loop() -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let before = odin.stored_sequence()?;
        let correlations_before = odin.stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?;
        assert!(
            !correlations_before.is_empty(),
            "activated Odin must hold its correlation before projection disappearance"
        );
        let projection = odin.state.borrow().options.idunn_projection.clone();
        let bytes = std::fs::read(&projection)?;

        std::fs::remove_file(&projection)?;
        for _ in 0..3 {
            odin.timers = ServingTimers::default();
            odin.pass()?;
        }
        assert_eq!(odin.stored_sequence()?, before, "nothing is published blind");
        assert_eq!(
            odin.stored_keys(OdinRuntimeTopologyCorrelationRecord::TYPE)?,
            correlations_before,
            "transiently absent projection file must never wipe stored correlations"
        );

        std::fs::write(&projection, bytes)?;
        odin.timers = ServingTimers::default();
        odin.pass()?;
        assert!(
            odin.stored_sequence()? > before,
            "publication resumes once the projection is readable"
        );

        std::fs::write(&projection, b"not a cultcache store")?;
        odin.timers = ServingTimers::default();
        assert_refused(&odin.pass().unwrap_err());
        Ok(())
    }

    #[test]
    fn a_failing_socket_is_retried_and_ends_odin_only_after_the_failure_limit() {
        let start = Instant::now();
        let mut since = None;
        let mut log_gate = LogGate::default();
        let fault = || Err(anyhow::anyhow!("socket fault"));
        assert!(!settle_poll(fault(), &mut since, start, &mut log_gate).unwrap());
        assert_eq!(since, Some(start));
        assert!(
            !settle_poll(
                fault(),
                &mut since,
                start + POLL_FAILURE_LIMIT - Duration::from_millis(1),
                &mut log_gate
            )
            .unwrap()
        );
        // A successful poll ends the run, so the same fault starts a new one.
        assert!(
            settle_poll(
                Ok(CultMeshRudpPollOutcome::Handled),
                &mut since,
                start,
                &mut log_gate
            )
            .unwrap()
        );
        assert_eq!(since, None);
        let restart = start + POLL_FAILURE_LIMIT;
        assert!(!settle_poll(fault(), &mut since, restart, &mut log_gate).unwrap());
        assert!(settle_poll(fault(), &mut since, restart + POLL_FAILURE_LIMIT, &mut log_gate).is_err());
    }

    #[test]
    fn accept_raw_document_and_retire_legacy_fail_when_write_lease_is_lost_and_end_serving_immediately()
    -> Result<()> {
        let mut odin = activated_odin()?;
        odin.pass()?;
        let stored_before =
            SingleFileMessagePackBackingStore::new(&odin.store).pull_all_read_only_snapshot()?;

        // Swap the lease while timers are NOT due.
        odin.swap_lease()?;
        odin.timers.last_projection_refresh = Some(Instant::now());
        odin.timers.last_heartbeat = Some(Instant::now());

        let err = provider_put(&odin, "ghostlight.doc.v1", "forbidden-after-lease-loss", vec![1])
            .unwrap_err();
        assert!(
            err.downcast_ref::<WriteLeaseLost>().is_some(),
            "accept_raw_document must fail with WriteLeaseLost: {err:#}"
        );
        assert_eq!(
            SingleFileMessagePackBackingStore::new(&odin.store).pull_all_read_only_snapshot()?,
            stored_before,
            "lost lease must prevent any write to topology.cc"
        );

        // `serving_pass` must now exit immediately with WriteLeaseLost even
        // though neither timer is due.
        let pass_err = odin.pass().unwrap_err();
        assert!(
            pass_err.downcast_ref::<WriteLeaseLost>().is_some(),
            "serving_pass must terminate immediately after lease loss on accept_raw_document: {pass_err:#}"
        );

        // `retire_legacy_correlations` must also enforce the write lease.
        let odin2 = activated_odin()?;
        odin2.swap_lease()?;
        let retire_err = odin2.state.borrow().retire_legacy_correlations().unwrap_err();
        assert!(
            retire_err.downcast_ref::<WriteLeaseLost>().is_some(),
            "retire_legacy_correlations must fail with WriteLeaseLost: {retire_err:#}"
        );
        Ok(())
    }

    #[test]
    fn generic_ingress_rejects_deep_payloads_degenerate_schemas_and_bad_keys() -> Result<()> {
        let odin = activated_odin()?;
        // Deeply nested (> 256 containers) generic MessagePack payload.
        let mut deep_payload: Vec<u8> = std::iter::repeat_n(0x91, 300).collect();
        deep_payload.push(0xc0);
        assert!(
            provider_put(&odin, "ghostlight.doc.v1", "deep", deep_payload).is_err(),
            "deeply nested generic payload must be rejected"
        );

        // Malformed / truncated / trailing-byte generic MessagePack payloads must
        // be rejected by `cultcache_rs::validate_msgpack_payload`.
        for (label, bad_payload) in [
            ("never-used 0xc1", vec![0xc1]),
            ("truncated bin32", vec![0xc6, 0x00, 0x00, 0x00, 0x10, 0x01, 0x02]),
            ("truncated str32", vec![0xdb, 0x00, 0x00, 0x00, 0x08, b'a', b'b']),
            ("unclosed array", vec![0x92, 0x01]),
            ("unclosed map", vec![0x81, 0x01]),
            ("trailing bytes", vec![0x01, 0x02]),
        ] {
            assert!(
                provider_put(&odin, "ghostlight.doc.v1", label, bad_payload).is_err(),
                "malformed generic payload ({label}) must be rejected"
            );
        }

        // Degenerate schemas and control chars / oversized schema_id.
        let oversized_schema = format!("ghostlight.{}.v1", "a".repeat(MAX_SCHEMA_ID_BYTES));
        for bad_schema in [
            "ghostlight..v1",
            "ghostlight.a..b.v1",
            ".ghostlight.v1",
            "ghostlight.bad\0seg.v1",
            "ghostlight.bad\nseg.v1",
            "ghostlight.bad/seg.v1",
            oversized_schema.as_str(),
        ] {
            assert!(
                provider_put(&odin, bad_schema, "k", vec![1]).is_err(),
                "schema {bad_schema:?} must be rejected"
            );
        }

        // Control chars and oversized record_key.
        let oversized_key = "k".repeat(MAX_RECORD_KEY_BYTES + 1);
        for bad_key in ["bad\0key", "bad\nkey", "bad\rkey", oversized_key.as_str()] {
            assert!(
                provider_put(&odin, "ghostlight.doc.v1", bad_key, vec![1]).is_err(),
                "key {bad_key:?} must be rejected"
            );
        }

        // 25-element MessagePack presence with deep 25th element rejected cleanly.
        let mut deep_presence = vec![0xdc, 0x00, 25];
        deep_presence.extend(std::iter::repeat_n(0xc0, 24));
        deep_presence.extend(std::iter::repeat_n(0x91, 1_000));
        deep_presence.push(0xc0);
        assert!(
            provider_put(
                &odin,
                GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA,
                "ghostlight",
                deep_presence
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn snapshot_filters_and_application_rejection_logging_are_bounded() {
        let base_query = |message_id: String| CultMeshRudpSnapshotQuery {
            session: cultmesh_rs::CultMeshRudpSessionKey {
                remote_addr: "127.0.0.1:1".parse().unwrap(),
                connection_id: 7,
            },
            message_id,
            requested_at_unix_millis: 1,
            schema_ids: Some(vec![GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()]),
            record_keys: Some(vec![TARGET.into()]),
        };
        let long_id = "m".repeat(MAX_MESSAGE_ID_BYTES + 1);
        for bad_id in ["", " bad", "bad\nline", "bad\0id", long_id.as_str()] {
            let query = base_query(bad_id.to_owned());
            assert!(validate_snapshot_filters(&query).is_err(), "{bad_id:?}");
            assert!(!exact_self_presence_query(&query), "{bad_id:?}");
        }

        // Repeated ApplicationRejected outcomes from the same peer IP are
        // rate-limited through LogGate rather than flooding stderr.
        let mut gate = LogGate::default();
        let now = Instant::now();
        for seq in 0..5 {
            let outcome = CultMeshRudpPollOutcome::ApplicationRejected(
                cultmesh_rs::CultMeshRudpApplicationRejection {
                    session: cultmesh_rs::CultMeshRudpSessionKey {
                        remote_addr: "127.0.0.1:4242".parse().unwrap(),
                        connection_id: seq,
                    },
                    operation: cultmesh_rs::CultMeshRudpApplicationOperation::DocumentPutRaw,
                    message_id: format!("msg-{seq}"),
                    record_key: Some("k".into()),
                    reason: cultmesh_rs::CultMeshRudpRejectionReason::SinkRefused(
                        "invalid document".into(),
                    ),
                },
            );
            assert!(progress_of(outcome, &mut gate, now + Duration::from_millis(seq as u64)));
        }
        assert_eq!(gate.suppressed_total, 4);
    }

    #[test]
    fn load_runtime_authority_uses_pre_captured_signer_descriptors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let idunn_signer =
            enroll_service_identity_at::<IdunnServiceIdentity>(&root.join("idunn.cc"))?;
        let provider_cred_path = root.join("provider.cc");
        let provider_signer =
            enroll_service_identity_at::<GameCultProviderHealthIdentity>(&provider_cred_path)?;
        let expected = IdunnExpectedIncarnationRecord {
            schema_version: IDUNN_EXPECTED_INCARNATION_SCHEMA.into(),
            target: TARGET.into(),
            plan_id: digest('1'),
            incarnation_id: "odin/generation-1".into(),
            sealed_release_id: digest('2'),
            source_repository: "github.com/GameCult/Odin".into(),
            source_revision: "3".repeat(40),
            recipe_sha256: digest('4'),
            runtime_id: "odin-runtime".into(),
            expected_signer_identity_id: provider_signer.entry().identity_id.clone(),
            health_contract: HEALTH_CONTRACT.into(),
            artifact_sha256: digest('5'),
            state_schema_generation: Some(STATE_SCHEMA_GENERATION.into()),
            state_contract_sha256: Some(STATE_CONTRACT_SHA256.into()),
            write_lease_required: true,
            route: Some(IdunnExpectedRoute {
                route_id: "odin-route".into(),
                transport: "rudp".into(),
                stable_endpoint: "rudp://odin.internal:1000".into(),
                candidate_endpoint: "rudp://127.0.0.1:17777".into(),
            }),
            capabilities: vec![IdunnExpectedCapability {
                capability: RENDEZVOUS_CAPABILITY.into(),
                schema: RENDEZVOUS_SCHEMA.into(),
                compatibility: RENDEZVOUS_COMPATIBILITY.into(),
                minimum_capacity: 1,
            }],
            dependencies: Vec::new(),
        };
        let now = unix_millis()?;
        let launch =
            IdunnRuntimeActivationLaunch::issue(&expected, digest('7'), now - 20, &idunn_signer)?;
        let activation = launch.activation().clone();
        let mut activation_cred = Vec::new();
        launch.write_credential(&mut activation_cred)?;
        let provider_cred = std::fs::read(&provider_cred_path)?;

        let bundle = root.join("bundle");
        std::fs::create_dir(&bundle)?;
        write_single_record(
            &bundle.join("expected.cc"),
            CultCacheEnvelope {
                key: TARGET.into(),
                r#type: IdunnExpectedIncarnationRecord::TYPE.into(),
                payload: expected.canonical_bytes()?,
                stored_at: rfc3339_millis(now - 30)?,
                schema_id: Some(IDUNN_EXPECTED_INCARNATION_SCHEMA.into()),
            },
        )?;
        write_single_record(
            &bundle.join("activation.cc"),
            CultCacheEnvelope {
                key: TARGET.into(),
                r#type: IdunnRuntimeActivationRecord::TYPE.into(),
                payload: activation.canonical_bytes()?,
                stored_at: rfc3339_millis(activation.issued_at_unix_millis)?,
                schema_id: Some(IDUNN_RUNTIME_ACTIVATION_SCHEMA.into()),
            },
        )?;

        // Bind a UDP socket BEFORE calling `load_runtime_authority` to prove
        // `load_runtime_authority` consumes the pre-captured descriptors and
        // never reaches for raw FD 3/4.
        let _socket = UdpSocket::bind("127.0.0.1:0")?;
        let loaded = load_runtime_authority(
            &bundle,
            (activation_cred.as_slice(), provider_cred.as_slice()),
        )?;
        assert_eq!(loaded.expected, expected);
        assert_eq!(loaded.activation, activation);
        Ok(())
    }

    #[test]
    fn require_own_projection_distinguishes_absent_file_from_missing_incarnation_in_one_read()
    -> Result<()> {
        let odin = activated_odin()?;
        let projection_path = odin.state.borrow().options.idunn_projection.clone();

        // Missing file -> retryable ProjectionUnreadable (NOT PresenceAuthorityRefused).
        std::fs::remove_file(&projection_path)?;
        let absent_err = odin.state.borrow().require_own_projection().unwrap_err();
        assert!(
            absent_err.downcast_ref::<ProjectionUnreadable>().is_some(),
            "{absent_err:#}"
        );
        assert!(
            absent_err
                .downcast_ref::<PresenceAuthorityRefused>()
                .is_none(),
            "{absent_err:#}"
        );

        // Present file omitting Odin's incarnation -> fatal PresenceAuthorityRefused.
        SingleFileMessagePackBackingStore::new(&projection_path)
            .compare_exchange_snapshot(&[], &[])?;
        let missing_incarnation_err = odin.state.borrow().require_own_projection().unwrap_err();
        assert_refused(&missing_incarnation_err);
        Ok(())
    }

    #[test]
    fn daemon_file_readers_fail_closed_on_directory_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("not-a-file");
        std::fs::create_dir(&dir)?;

        assert!(read_process_write_lease(&dir).is_err());
        assert!(prior_self_publisher_sequence(&dir, "signer-1", &[0u8; 32]).is_err());
        assert!(incarnation_keys(&dir, IdunnExpectedIncarnationRecord::TYPE).is_err());
        Ok(())
    }

    #[test]
    fn log_gate_per_subject_throttles_cycling_attacker_rejection_reasons() {
        let mut gate = LogGate::default();
        let t0 = Instant::now();
        let subject = "rejected CultMesh RUDP DocumentPutRaw from 10.77.0.99";
        assert_eq!(
            gate.admit_per_subject(subject, "Odin accepts no a1.x document from a provider", t0),
            Some(0)
        );
        for i in 2..=10 {
            assert_eq!(
                gate.admit_per_subject(
                    subject,
                    &format!("Odin accepts no a{i}.x document from a provider"),
                    t0 + Duration::from_secs(1),
                ),
                None,
                "cycling reason {i} must stay suppressed within interval"
            );
        }
        assert_eq!(
            gate.admit_per_subject(
                subject,
                "Odin accepts no a11.x document from a provider",
                t0 + REPEATED_LOG_INTERVAL + Duration::from_secs(1),
            ),
            Some(9)
        );
    }

    #[test]
    fn public_document_rejects_peer_envelope_spoofing_presence_schema() -> Result<()> {
        let odin = activated_odin()?;
        let projections = CultCacheIdunnProjectionSource::new(&odin.state.borrow().options.idunn_projection);
        let spoofed = CultCacheEnvelope {
            key: "heimdall".into(),
            r#type: "ghostlight.spoof".into(),
            payload: vec![1],
            stored_at: rfc3339_millis(unix_millis()?)?,
            schema_id: Some(GAMECULT_RUNTIME_PRESENCE_HEALTH_SCHEMA.into()),
        };
        assert!(
            odin.state
                .borrow()
                .public_document(&projections, &spoofed)?
                .is_none(),
            "B-R7-3: peer envelope with mismatched presence schema_id must be rejected"
        );
        let legitimate = CultCacheEnvelope {
            key: "heimdall".into(),
            r#type: "ghostlight.status".into(),
            payload: vec![1],
            stored_at: rfc3339_millis(unix_millis()?)?,
            schema_id: Some("ghostlight.status.v1".into()),
        };
        assert!(
            odin.state
                .borrow()
                .public_document(&projections, &legitimate)?
                .is_some(),
            "legitimate peer envelope with matching schema_id must still be served"
        );
        Ok(())
    }
}
