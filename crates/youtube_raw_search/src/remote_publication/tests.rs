use super::*;
use crate::{GenerationBuilder, PublisherPaths, RawSearchEngine, build_index};
use axum::body::Body;
use flate2::{Compression, write::GzEncoder};
use serde::Serialize;
use serde_json::json;
use std::{io::Write, time::Duration};
use tempfile::TempDir;
use youtube_index_store::{ChannelDocument, IndexOperationState, VideoReplacement};
use youtube_ingest::TranscriptChunk;
use youtube_search_service::SearchParams;

struct Fixture {
    root: TempDir,
    engine: Arc<ReloadableEngine>,
    store: Arc<MutationStore>,
    publisher: Arc<Publisher>,
    publication: RemotePublication,
}

fn chunk(video_id: &str, token: &str) -> TranscriptChunk {
    serde_json::from_value(json!({
        "id": format!("{video_id}-0"),
        "youtuber_id": "creator",
        "youtuber_handle": "@creator",
        "youtuber_name": "Creator",
        "channel_id": "UCcreator",
        "video_id": video_id,
        "title": "Video",
        "text": token,
        "sequence": 0,
        "t_start_ms": 0,
        "t_end_ms": 1000,
        "uploader_id": "creator"
    }))
    .unwrap()
}

fn channel() -> ChannelDocument {
    ChannelDocument {
        id: "creator".to_string(),
        handle: "@creator".to_string(),
        name: "Creator".to_string(),
        channel_id: "UCcreator".to_string(),
        uploads_playlist: None,
        public_video_count: 1,
        indexed_video_count: 1,
        indexed_chunk_count: 1,
        avatar_url: None,
    }
}

fn write_gzip_lines(path: &Path, values: &[impl Serialize]) {
    let mut output = GzEncoder::new(File::create(path).unwrap(), Compression::fast());
    for value in values {
        serde_json::to_writer(&mut output, value).unwrap();
        output.write_all(b"\n").unwrap();
    }
    output.finish().unwrap();
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let chunks_gzip = root.path().join("chunks.jsonl.gz");
    let channels_gzip = root.path().join("channels.jsonl.gz");
    write_gzip_lines(&chunks_gzip, &[chunk("base-video", "basetoken")]);
    write_gzip_lines(&channels_gzip, &[channel()]);
    let chunks = root.path().join("chunks.jsonl");
    let channels = root.path().join("channels.jsonl");
    writeln!(
        File::create(&chunks).unwrap(),
        "{}",
        serde_json::to_string(&chunk("base-video", "basetoken")).unwrap()
    )
    .unwrap();
    writeln!(
        File::create(&channels).unwrap(),
        "{}",
        serde_json::to_string(&channel()).unwrap()
    )
    .unwrap();
    let base_index = root.path().join("base-index");
    build_index(&chunks, &channels, &base_index).unwrap();
    let state = root.path().join("state");
    let publisher = Arc::new(Publisher::new(PublisherPaths {
        base_chunks_gzip: chunks_gzip,
        base_channels_gzip: channels_gzip,
        base_index: base_index.clone(),
        state_directory: state.clone(),
    }));
    let store = Arc::new(MutationStore::open(&state.join("mutations.sqlite3")).unwrap());
    let engine = Arc::new(ReloadableEngine::new(
        RawSearchEngine::open(&base_index).unwrap(),
        0,
    ));
    let publication = RemotePublication::new(
        Arc::clone(&engine),
        Arc::clone(&store),
        Arc::clone(&publisher),
    )
    .unwrap();
    Fixture {
        root,
        engine,
        store,
        publisher,
        publication,
    }
}

fn replace(store: &MutationStore, video_id: &str, token: &str, key: &str) -> u64 {
    store
        .replace_video(
            VideoReplacement::new(video_id, &[chunk(video_id, token)]).unwrap(),
            key,
        )
        .unwrap()
        .sequence
        .unwrap()
}

fn detached_for_job(fixture: &Fixture, job: &RemoteJobResponse) -> (PathBuf, GenerationManifest) {
    let snapshot = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(SNAPSHOT_FILE);
    let snapshot_store = MutationStore::open_snapshot_read_only(&snapshot).unwrap();
    let output = fixture.root.path().join(format!("built-{}", job.job_id));
    GenerationBuilder::new(
        fixture.root.path().join("chunks.jsonl.gz"),
        fixture.root.path().join("channels.jsonl.gz"),
    )
    .build(&snapshot_store, &job.compatibility, &output)
    .unwrap();
    let manifest =
        serde_json::from_slice(&fs::read(output.join(GENERATION_MANIFEST)).unwrap()).unwrap();
    (output, manifest)
}

async fn accept(
    publication: &RemotePublication,
    job: &RemoteJobResponse,
    manifest: GenerationManifest,
) {
    publication
        .accept_manifest(
            &job.job_id,
            GenerationUploadRequest {
                target_sequence: job.target_sequence,
                compatibility: job.compatibility.clone(),
                manifest,
            },
        )
        .await
        .unwrap();
}

async fn upload(
    publication: &RemotePublication,
    job: &RemoteJobResponse,
    generation: &Path,
    name: &str,
) {
    let bytes = fs::read(generation.join(name)).unwrap();
    publication
        .upload_file(
            &job.job_id,
            name,
            Some(u64::try_from(bytes.len()).unwrap()),
            Body::from(bytes),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn corrupted_upload_is_removed_and_restart_preserves_n_plus_one() {
    let fixture = fixture();
    let sequence_n = replace(&fixture.store, "video-n", "snapshotonly", "operation-n");
    let job = fixture.publication.prepare().await.unwrap();
    assert_eq!(job.target_sequence, sequence_n);
    let sequence_n_plus_one = replace(
        &fixture.store,
        "video-n-plus-one",
        "nextsnapshot",
        "operation-n-plus-one",
    );
    let (generation, manifest) = detached_for_job(&fixture, &job);
    assert_eq!(
        required_upload_space(&manifest).unwrap(),
        MIN_FREE_AFTER_UPLOAD_BYTES + manifest.files.values().map(|file| file.bytes).sum::<u64>()
    );
    accept(&fixture.publication, &job, manifest).await;

    let first = RAW_GENERATION_FILES[0];
    let mut corrupt = fs::read(generation.join(first)).unwrap();
    corrupt[0] ^= 0xff;
    assert!(matches!(
        fixture
            .publication
            .upload_file(
                &job.job_id,
                first,
                Some(corrupt.len() as u64),
                Body::from(corrupt)
            )
            .await,
        Err(IndexStoreError::InvalidInput(_))
    ));
    let incoming = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(GENERATION_DIRECTORY);
    assert!(!incoming.join(first).exists());
    assert!(!incoming.join(format!(".{first}.part")).exists());

    upload(&fixture.publication, &job, &generation, first).await;
    let mut corrupted_final = fs::read(incoming.join(first)).unwrap();
    corrupted_final[0] ^= 0xff;
    fs::write(incoming.join(first), corrupted_final).unwrap();
    upload(&fixture.publication, &job, &generation, first).await;
    for name in RAW_GENERATION_FILES
        .into_iter()
        .skip(1)
        .take(RAW_GENERATION_FILES.len() - 2)
    {
        upload(&fixture.publication, &job, &generation, name).await;
    }
    let last = RAW_GENERATION_FILES.len() - 1;
    fs::copy(
        generation.join(RAW_GENERATION_FILES[last]),
        incoming.join(RAW_GENERATION_FILES[last]),
    )
    .unwrap();
    assert!(matches!(
        fixture.publication.activate(&job.job_id).await,
        Err(IndexStoreError::Conflict(_))
    ));

    let restarted = RemotePublication::new(
        Arc::clone(&fixture.engine),
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.publisher),
    )
    .unwrap();
    let persisted = restarted.status(&job.job_id).await.unwrap();
    assert_eq!(
        persisted.completed_files.len(),
        RAW_GENERATION_FILES.len() - 1
    );
    assert!(matches!(
        restarted.activate(&job.job_id).await,
        Err(IndexStoreError::Conflict(_))
    ));
    upload(&restarted, &job, &generation, RAW_GENERATION_FILES[last]).await;
    let activated = restarted.activate(&job.job_id).await.unwrap();
    assert_eq!(activated.status, RemoteJobStatus::Activated);
    assert_eq!(fixture.engine.sequence(), sequence_n);
    assert_eq!(
        fixture.store.operation("operation-n").unwrap().state,
        IndexOperationState::Published
    );
    assert_eq!(
        fixture
            .store
            .operation("operation-n-plus-one")
            .unwrap()
            .state,
        IndexOperationState::Durable
    );
    assert_eq!(fixture.store.last_sequence().unwrap(), sequence_n_plus_one);
    let active = fixture.engine.active().unwrap();
    assert_eq!(found(&active, "snapshotonly"), 1);
    assert_eq!(found(&active, "nextsnapshot"), 0);
}

#[tokio::test]
async fn restart_checks_a_snapshot_only_until_its_job_is_activated() {
    let fixture = fixture();
    replace(&fixture.store, "video-n", "snapshotonly", "operation-n");
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    let snapshot = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(SNAPSHOT_FILE);
    let restart = || {
        RemotePublication::new(
            Arc::clone(&fixture.engine),
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.publisher),
        )
    };
    let intact = fs::read(&snapshot).unwrap();
    let mut damaged = intact.clone();
    *damaged.last_mut().unwrap() ^= 0xff;

    fs::write(&snapshot, &damaged).unwrap();
    assert!(matches!(restart(), Err(IndexStoreError::InvalidInput(_))));

    fs::write(&snapshot, &intact).unwrap();
    accept(&fixture.publication, &job, manifest).await;
    for name in RAW_GENERATION_FILES {
        upload(&fixture.publication, &job, &generation, name).await;
    }
    fixture.publication.activate(&job.job_id).await.unwrap();
    fs::write(&snapshot, &damaged).unwrap();
    let restarted = restart().expect("an activated job's snapshot is not read again");
    assert_eq!(
        restarted.status(&job.job_id).await.unwrap().status,
        RemoteJobStatus::Activated
    );
}

#[tokio::test]
async fn restart_retires_a_schema_seven_v1_prepared_job_and_prepares_v2() {
    for legacy_format in ["raw-index-schema-7-v1", "raw-index-schema-8-v1"] {
        let fixture = fixture();
        let sequence = replace(
            &fixture.store,
            "video-migration",
            "migrationtoken",
            "operation-migration",
        );
        fixture.publication.prepare().await.unwrap();
        let state_path = fixture.publication.state_path();
        let mut legacy: PersistedJob =
            serde_json::from_reader(File::open(&state_path).unwrap()).unwrap();
        let old_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
        legacy.compatibility.generation_format = legacy_format.to_string();
        legacy.job_id = job_id(
            legacy.target_sequence,
            &legacy.snapshot_blake3,
            &legacy.compatibility,
        );
        let legacy_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
        fs::rename(&old_directory, &legacy_directory).unwrap();
        serde_json::to_writer_pretty(File::create(&state_path).unwrap(), &legacy).unwrap();

        let restarted = RemotePublication::new(
            Arc::clone(&fixture.engine),
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.publisher),
        )
        .unwrap();
        assert!(!legacy_directory.exists());
        assert!(!state_path.exists());
        assert_eq!(
            fixture
                .store
                .operation("operation-migration")
                .unwrap()
                .state,
            IndexOperationState::Durable
        );

        let fresh = restarted.prepare().await.unwrap();
        assert_eq!(fresh.target_sequence, sequence);
        assert_eq!(
            fresh.compatibility.generation_format,
            crate::RAW_GENERATION_FORMAT
        );
        assert_ne!(fresh.job_id, legacy.job_id);
        assert!(
            restarted
                .job_directory(&fresh.job_id)
                .unwrap()
                .join(SNAPSHOT_FILE)
                .is_file()
        );
    }
}

/// A manifest without the files schema 9 added.
fn without_sidecars(mut manifest: GenerationManifest) -> GenerationManifest {
    for sidecar in ["accelerators.bin", "bitmaps.bin", "plan-bounds.bin"] {
        assert!(manifest.files.remove(sidecar).is_some(), "{sidecar}");
    }
    manifest
}

#[tokio::test]
async fn restart_retires_a_manifest_accepted_job_of_an_older_schema() {
    // Schema-8 jobs are what a reader advertising schema-8-v2 persisted before
    // publication was pinned back to schema 7; schema-7-v2 jobs are what a
    // reader persisted before the schema-9 switch; schema-9 jobs are what it
    // persisted before schema 10, and schema-10 jobs before schema 11.
    for (legacy_format, schema) in [
        ("raw-index-schema-7-v1", 7),
        ("raw-index-schema-7-v2", 7),
        ("raw-index-schema-8-v1", 8),
        ("raw-index-schema-8-v2", 8),
        ("raw-index-schema-9-v1", 9),
        ("raw-index-schema-10-v1", 10),
    ] {
        let fixture = fixture();
        replace(
            &fixture.store,
            "video-v1-accepted",
            "v1acceptedtoken",
            "operation-v1-accepted",
        );
        let prepared = fixture.publication.prepare().await.unwrap();
        let (_generation, manifest) = detached_for_job(&fixture, &prepared);

        let state_path = fixture.publication.state_path();
        let mut legacy: PersistedJob =
            serde_json::from_reader(File::open(&state_path).unwrap()).unwrap();
        let old_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
        legacy.compatibility.generation_format = legacy_format.to_string();
        legacy.job_id = job_id(
            legacy.target_sequence,
            &legacy.snapshot_blake3,
            &legacy.compatibility,
        );
        legacy.status = RemoteJobStatus::ManifestAccepted;
        let mut manifest = if schema >= 9 {
            manifest
        } else {
            without_sidecars(manifest)
        };
        manifest.schema_version = schema;
        if schema == 8 {
            let entry = manifest.files["postings.bin"].clone();
            manifest.files.insert("broad-single.bin".to_string(), entry);
        }
        legacy.manifest = Some(manifest);
        legacy.completed_files.insert("channels.json".to_string());
        let legacy_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
        fs::rename(&old_directory, &legacy_directory).unwrap();
        serde_json::to_writer_pretty(File::create(&state_path).unwrap(), &legacy).unwrap();

        RemotePublication::new(
            Arc::clone(&fixture.engine),
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.publisher),
        )
        .unwrap();
        assert!(!legacy_directory.exists());
        assert!(!state_path.exists());
        assert_eq!(
            fixture
                .store
                .operation("operation-v1-accepted")
                .unwrap()
                .state,
            IndexOperationState::Durable
        );
    }
}

#[tokio::test]
async fn restart_retires_a_valid_incompatible_manifest_accepted_job() {
    let fixture = fixture();
    replace(
        &fixture.store,
        "video-accepted-migration",
        "acceptedmigrationtoken",
        "operation-accepted-migration",
    );
    let prepared = fixture.publication.prepare().await.unwrap();
    let (_generation, manifest) = detached_for_job(&fixture, &prepared);
    let mut manifest = without_sidecars(manifest);
    manifest.schema_version = 6;
    manifest.files.remove("bigrams.text.bin");
    manifest.files.remove("bigrams.title.bin");
    manifest.files.remove("broad-single.bin");

    let state_path = fixture.publication.state_path();
    let mut legacy: PersistedJob =
        serde_json::from_reader(File::open(&state_path).unwrap()).unwrap();
    let old_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
    legacy.compatibility.generation_format = "raw-index-schema-6-v1".to_string();
    legacy.job_id = job_id(
        legacy.target_sequence,
        &legacy.snapshot_blake3,
        &legacy.compatibility,
    );
    legacy.status = RemoteJobStatus::ManifestAccepted;
    legacy.manifest = Some(manifest);
    legacy.completed_files.insert("channels.json".to_string());
    let legacy_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
    fs::rename(&old_directory, &legacy_directory).unwrap();
    serde_json::to_writer_pretty(File::create(&state_path).unwrap(), &legacy).unwrap();

    RemotePublication::new(
        Arc::clone(&fixture.engine),
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.publisher),
    )
    .unwrap();
    assert!(!legacy_directory.exists());
    assert!(!state_path.exists());
    assert_eq!(
        fixture
            .store
            .operation("operation-accepted-migration")
            .unwrap()
            .state,
        IndexOperationState::Durable
    );
}

/// The files move out of the job before the active manifest names them.
#[tokio::test]
async fn activation_resumes_after_a_crash_between_moving_and_activating() {
    let fixture = fixture();
    let sequence = replace(
        &fixture.store,
        "video-moved",
        "movedtoken",
        "operation-moved",
    );
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    accept(&fixture.publication, &job, manifest).await;
    for name in RAW_GENERATION_FILES {
        upload(&fixture.publication, &job, &generation, name).await;
    }
    // The receiver writes the manifest beside the files.
    let uploaded = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(GENERATION_DIRECTORY);
    assert!(uploaded.join(GENERATION_MANIFEST).is_file());
    let moved = fixture
        .publisher
        .state_directory()
        .join(format!("generations/{sequence:020}"));
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(&uploaded, &moved).unwrap();

    let restarted = RemotePublication::new(
        Arc::clone(&fixture.engine),
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.publisher),
    )
    .unwrap();
    assert_eq!(restarted.prepare().await.unwrap().job_id, job.job_id);
    let activated = restarted.activate(&job.job_id).await.unwrap();
    assert_eq!(activated.status, RemoteJobStatus::Activated);
    assert_eq!(fixture.engine.sequence(), sequence);
    assert_eq!(found(&fixture.engine.active().unwrap(), "movedtoken"), 1);
}

/// A crash after a generation is moved into place and before it is activated,
/// or a rollback to the one before it, leaves a directory that nothing serves.
/// If an upgrade then changes the format, the same mutations are built again
/// under the same sequence, with a different manifest.
#[tokio::test]
async fn an_unserved_generation_of_another_format_does_not_block_its_sequence() {
    let fixture = fixture();
    let sequence = replace(
        &fixture.store,
        "video-unserved",
        "unservedtoken",
        "operation-unserved",
    );
    let job = fixture.publication.prepare().await.unwrap();
    assert_eq!(job.target_sequence, sequence);
    let (generation, manifest) = detached_for_job(&fixture, &job);

    let unserved = fixture
        .publisher
        .state_directory()
        .join(format!("generations/{sequence:020}"));
    fs::create_dir_all(&unserved).unwrap();
    fs::write(unserved.join("postings.bin"), b"RAWPOS01").unwrap();
    let mut older = manifest.clone();
    older.schema_version = 9;
    fs::write(
        unserved.join(GENERATION_MANIFEST),
        manifest_bytes(&older).unwrap(),
    )
    .unwrap();

    accept(&fixture.publication, &job, manifest.clone()).await;
    for name in RAW_GENERATION_FILES {
        upload(&fixture.publication, &job, &generation, name).await;
    }
    let activated = fixture.publication.activate(&job.job_id).await.unwrap();
    assert_eq!(activated.status, RemoteJobStatus::Activated);
    assert_eq!(fixture.engine.sequence(), sequence);
    assert_eq!(found(&fixture.engine.active().unwrap(), "unservedtoken"), 1);
    assert_eq!(
        fs::read(unserved.join(GENERATION_MANIFEST)).unwrap(),
        manifest_bytes(&manifest).unwrap()
    );
}

#[tokio::test]
async fn restart_fails_closed_before_retiring_malformed_incompatible_state() {
    let fixture = fixture();
    replace(
        &fixture.store,
        "video-malformed",
        "malformedtoken",
        "operation-malformed",
    );
    fixture.publication.prepare().await.unwrap();
    let state_path = fixture.publication.state_path();
    let mut legacy: PersistedJob =
        serde_json::from_reader(File::open(&state_path).unwrap()).unwrap();
    let original_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
    legacy.compatibility.generation_format = "raw-index-schema-6-v1".to_string();
    legacy.job_id = "../escape".to_string();
    serde_json::to_writer_pretty(File::create(&state_path).unwrap(), &legacy).unwrap();

    assert!(matches!(
        RemotePublication::new(
            Arc::clone(&fixture.engine),
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.publisher),
        ),
        Err(IndexStoreError::InvalidInput(_))
    ));
    assert!(state_path.is_file());
    assert!(original_directory.is_dir());
    assert_eq!(
        fixture
            .store
            .operation("operation-malformed")
            .unwrap()
            .state,
        IndexOperationState::Durable
    );
}

#[tokio::test]
async fn restart_preserves_an_incompatible_job_with_a_malformed_manifest() {
    let fixture = fixture();
    replace(
        &fixture.store,
        "video-malformed-manifest",
        "malformedmanifesttoken",
        "operation-malformed-manifest",
    );
    let prepared = fixture.publication.prepare().await.unwrap();
    let (_generation, manifest) = detached_for_job(&fixture, &prepared);
    let state_path = fixture.publication.state_path();
    let mut legacy: PersistedJob =
        serde_json::from_reader(File::open(&state_path).unwrap()).unwrap();
    let old_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
    legacy.compatibility.generation_format = "raw-index-schema-6-v1".to_string();
    legacy.job_id = job_id(
        legacy.target_sequence,
        &legacy.snapshot_blake3,
        &legacy.compatibility,
    );
    legacy.status = RemoteJobStatus::ManifestAccepted;
    // A schema-seven manifest is not structurally valid for the persisted
    // schema-six compatibility and must not authorize derived-state deletion.
    legacy.manifest = Some(manifest);
    let legacy_directory = fixture.publication.job_directory(&legacy.job_id).unwrap();
    fs::rename(&old_directory, &legacy_directory).unwrap();
    serde_json::to_writer_pretty(File::create(&state_path).unwrap(), &legacy).unwrap();

    assert!(matches!(
        RemotePublication::new(
            Arc::clone(&fixture.engine),
            Arc::clone(&fixture.store),
            Arc::clone(&fixture.publisher),
        ),
        Err(IndexStoreError::InvalidInput(_))
    ));
    assert!(state_path.is_file());
    assert!(legacy_directory.is_dir());
    assert_eq!(
        fixture
            .store
            .operation("operation-malformed-manifest")
            .unwrap()
            .state,
        IndexOperationState::Durable
    );
}

#[tokio::test]
async fn prepare_records_its_job_after_the_request_is_dropped() {
    let fixture = fixture();
    let sequence = replace(&fixture.store, "video-n", "snapshotonly", "operation-n");
    // Hold serialization so the detached prepare cannot finish before the
    // request is dropped, even when the fixture's export completes instantly.
    let operation = fixture.publication.operation.lock().await;
    let abandoned = tokio::time::timeout(Duration::ZERO, fixture.publication.prepare()).await;
    assert!(
        abandoned.is_err(),
        "prepare must wait for the operation lock"
    );
    drop(operation);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !fixture.publication.state_path().exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "abandoned prepare never recorded its job"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let recorded = fixture.publication.load_job().unwrap();
    assert_eq!(recorded.target_sequence, sequence);
    assert_eq!(recorded.status, RemoteJobStatus::Prepared);
    let retried = fixture.publication.prepare().await.unwrap();
    assert_eq!(retried.job_id, recorded.job_id);
}

/// On 2026-12-24 the worker was stopped in the middle of an upload. Its
/// connection stayed open, so the upload kept the lock and every later
/// prepare waited out its one-hour timeout.
#[tokio::test]
async fn an_upload_that_stops_arriving_releases_the_next_publication_step() {
    let mut fixture = fixture();
    fixture.publication.upload_idle_timeout = Duration::from_millis(50);
    replace(&fixture.store, "video-n", "stalled", "operation-n");
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    accept(&fixture.publication, &job, manifest).await;
    let name = "postings.bin";
    let bytes = fs::read(generation.join(name)).unwrap();
    let (mut worker, reader) = tokio::io::duplex(bytes.len());
    worker.write_all(&bytes[..bytes.len() / 2]).await.unwrap();

    let stalled = tokio::time::timeout(
        Duration::from_secs(20),
        fixture.publication.upload_file(
            &job.job_id,
            name,
            Some(u64::try_from(bytes.len()).unwrap()),
            Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
        ),
    )
    .await
    .expect("the upload must not wait for a worker that is gone");
    assert!(matches!(stalled, Err(IndexStoreError::Unavailable { .. })));

    let resumed = tokio::time::timeout(Duration::from_secs(20), fixture.publication.prepare())
        .await
        .expect("prepare must get the lock back")
        .unwrap();
    assert_eq!(resumed.job_id, job.job_id);
    assert!(!resumed.completed_files.contains(name));
    upload(&fixture.publication, &job, &generation, name).await;
    drop(worker);
}

#[tokio::test]
async fn compatibility_manifest_and_names_fail_closed_and_are_idempotent() {
    let fixture = fixture();
    replace(&fixture.store, "video-n", "snapshotonly", "operation-n");
    let job = fixture.publication.prepare().await.unwrap();
    let same_job = fixture.publication.prepare().await.unwrap();
    assert_eq!(same_job.job_id, job.job_id);
    let (generation, manifest) = detached_for_job(&fixture, &job);

    let mut wrong_compatibility = job.compatibility.clone();
    wrong_compatibility.generation_format.push_str("-wrong");
    assert!(matches!(
        fixture
            .publication
            .accept_manifest(
                &job.job_id,
                GenerationUploadRequest {
                    target_sequence: job.target_sequence,
                    compatibility: wrong_compatibility,
                    manifest: manifest.clone(),
                }
            )
            .await,
        Err(IndexStoreError::Conflict(_))
    ));

    let mut extra_file = manifest.clone();
    extra_file.files.insert(
        "../escape".to_string(),
        GenerationFile {
            bytes: 1,
            blake3: blake3::hash(b"x").to_hex().to_string(),
        },
    );
    assert!(matches!(
        fixture
            .publication
            .accept_manifest(
                &job.job_id,
                GenerationUploadRequest {
                    target_sequence: job.target_sequence,
                    compatibility: job.compatibility.clone(),
                    manifest: extra_file,
                }
            )
            .await,
        Err(IndexStoreError::InvalidInput(_))
    ));

    accept(&fixture.publication, &job, manifest.clone()).await;
    accept(&fixture.publication, &job, manifest.clone()).await;
    assert!(matches!(
        fixture
            .publication
            .upload_file(&job.job_id, "../postings.bin", None, Body::from("x"))
            .await,
        Err(IndexStoreError::InvalidInput(_))
    ));
    upload(
        &fixture.publication,
        &job,
        &generation,
        RAW_GENERATION_FILES[0],
    )
    .await;
    upload(
        &fixture.publication,
        &job,
        &generation,
        RAW_GENERATION_FILES[0],
    )
    .await;
    let mut different = manifest;
    different.documents = different.documents.saturating_add(1);
    assert!(matches!(
        fixture
            .publication
            .accept_manifest(
                &job.job_id,
                GenerationUploadRequest {
                    target_sequence: job.target_sequence,
                    compatibility: job.compatibility,
                    manifest: different,
                }
            )
            .await,
        Err(IndexStoreError::Conflict(_))
    ));
}

fn found(engine: &RawSearchEngine, query: &str) -> u64 {
    engine
        .search(&SearchParams {
            q: query.to_string(),
            ..SearchParams::default()
        })
        .unwrap()["found"]
        .as_u64()
        .unwrap()
}

// The receiver's schema must be the one the reader advertises and the
// publisher builds; they once disagreed (7 vs 8) and every publication failed.
#[test]
fn receiver_schema_matches_the_advertised_generation_format() {
    let advertised = crate::RAW_GENERATION_FORMAT
        .strip_prefix("raw-index-schema-")
        .and_then(|rest| rest.split('-').next())
        .and_then(|number| number.parse::<u8>().ok())
        .expect("format names its schema");
    assert_eq!(GENERATION_SCHEMA_VERSION, advertised);
}

#[tokio::test(flavor = "current_thread")]
async fn activation_acknowledgement_does_not_block_request_executor() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let fixture = fixture();
    let sequence = replace(
        &fixture.store,
        "video-background",
        "visible",
        "background-ack",
    );
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    accept(&fixture.publication, &job, manifest).await;
    for name in RAW_GENERATION_FILES {
        upload(&fixture.publication, &job, &generation, name).await;
    }
    let store = Arc::clone(&fixture.store);
    let (locked_send, locked_recv) = mpsc::channel();
    let (release_send, release_recv) = mpsc::channel();
    let released = Arc::new(AtomicBool::new(false));
    let released_by_holder = Arc::clone(&released);
    let holder = std::thread::spawn(move || {
        store
            .with_snapshot(|_, _| {
                locked_send.send(()).unwrap();
                // An OS-thread watchdog also releases the old implementation,
                // which blocks this test's entire single-thread Tokio runtime.
                let _ = release_recv.recv_timeout(Duration::from_secs(2));
                released_by_holder.store(true, Ordering::Release);
                Ok(())
            })
            .unwrap();
    });
    locked_recv.recv_timeout(Duration::from_secs(2)).unwrap();
    let publication = fixture.publication.clone();
    let activation = tokio::spawn(async move { publication.activate(&job.job_id).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fixture.engine.sequence() != sequence {
        assert!(
            std::time::Instant::now() < deadline,
            "activation never swapped"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let executor_progressed = !released.load(Ordering::Acquire);
    // Disconnect the caller while the background durable acknowledgement is
    // blocked. The background task must keep exclusive publication ownership.
    activation.abort();
    let _ = activation.await;
    let serialized_after_disconnect = fixture.publication.operation.try_lock().is_err();
    let _ = release_send.send(());
    holder.join().unwrap();
    let _completed = fixture.publication.operation.lock().await;
    assert!(
        executor_progressed,
        "SQLite acknowledgement blocked the request executor"
    );
    assert!(
        serialized_after_disconnect,
        "request cancellation released an active publication"
    );
    assert_eq!(
        fixture.publication.load_job().unwrap().status,
        RemoteJobStatus::Activated
    );
    assert_eq!(
        fixture.store.operation("background-ack").unwrap().state,
        IndexOperationState::Published
    );
}

#[cfg(unix)]
#[tokio::test]
async fn identical_file_reuse_keeps_incoming_hash_validation_and_shares_only_verified_bytes() {
    use std::os::unix::fs::MetadataExt;
    let fixture = fixture();
    replace(
        &fixture.store,
        "video-reuse",
        "replacement",
        "reuse-fixture",
    );
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    let name = "channels.json";
    let active_file = fixture.root.path().join("base-index").join(name);
    let bytes = fs::read(generation.join(name)).unwrap();
    assert_eq!(fs::read(&active_file).unwrap(), bytes);
    accept(&fixture.publication, &job, manifest).await;
    let target = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(GENERATION_DIRECTORY)
        .join(name);
    assert!(
        fixture
            .publication
            .upload_file(
                &job.job_id,
                name,
                Some(u64::try_from(bytes.len()).unwrap()),
                Body::from(vec![b'x'; bytes.len()])
            )
            .await
            .is_err()
    );
    assert!(!target.exists());
    assert_eq!(fs::read(&active_file).unwrap(), bytes);
    upload(&fixture.publication, &job, &generation, name).await;
    assert_eq!(
        fs::metadata(&active_file).unwrap().ino(),
        fs::metadata(&target).unwrap().ino()
    );
    assert_eq!(fs::read(target).unwrap(), bytes);
}

#[cfg(unix)]
#[tokio::test]
async fn corrupt_active_file_is_not_reused_even_when_manifest_digest_matches() {
    use std::os::unix::fs::MetadataExt;
    let fixture = fixture();
    replace(
        &fixture.store,
        "video-repair",
        "replacement",
        "repair-fixture",
    );
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    let name = "channels.json";
    let active_file = fixture.root.path().join("base-index").join(name);
    let bytes = fs::read(generation.join(name)).unwrap();
    assert_eq!(fs::read(&active_file).unwrap(), bytes);
    accept(&fixture.publication, &job, manifest).await;
    // Same length and unchanged accepted manifest: only rehashing the source
    // detects this defect before it can contaminate the new generation.
    fs::write(&active_file, vec![b'x'; bytes.len()]).unwrap();
    upload(&fixture.publication, &job, &generation, name).await;
    let target = fixture
        .publication
        .job_directory(&job.job_id)
        .unwrap()
        .join(GENERATION_DIRECTORY)
        .join(name);
    assert_ne!(
        fs::metadata(&active_file).unwrap().ino(),
        fs::metadata(&target).unwrap().ino()
    );
    assert_eq!(fs::read(target).unwrap(), bytes);
}

#[tokio::test]
async fn failed_recent_query_warmup_does_not_activate_generation() {
    let fixture = fixture();
    replace(&fixture.store, "video-warm", "newtoken", "warm-failure");
    let job = fixture.publication.prepare().await.unwrap();
    let (generation, manifest) = detached_for_job(&fixture, &job);
    let invalid = SearchParams {
        q: "newtoken".into(),
        query_by: Some("unsupported-field".into()),
        ..SearchParams::default()
    };
    assert!(
        fixture
            .publisher
            .install_verified_generation(
                job.target_sequence,
                &generation,
                &serde_json::to_vec(&manifest).unwrap(),
                &[invalid]
            )
            .is_err()
    );
    assert_eq!(fixture.engine.sequence(), 0);
    assert!(
        !fixture
            .root
            .path()
            .join("state/active-generation.json")
            .exists()
    );
    assert!(generation.exists());
    assert_eq!(
        fixture.store.operation("warm-failure").unwrap().state,
        IndexOperationState::Durable
    );
}
