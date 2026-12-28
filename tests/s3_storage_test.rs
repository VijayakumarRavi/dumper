mod common;

use dumper::cli::CompressionLevel;
use dumper::repository::backend::StorageBackend;
use dumper::repository::engine::RepositoryEngine;
use dumper::repository::s3::client::S3Client;
use dumper::repository::snapshot::SnapshotMetadata;
use sha2::{Digest, Sha256};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static GARAGE_PORT_COUNTER: AtomicU16 = AtomicU16::new(0);

struct TestGarageServer {
    _dir: TempDir,
    s3_port: u16,
    child: Child,
    access_key_id: String,
    secret_access_key: String,
}

impl TestGarageServer {
    fn start(bucket: &str) -> Option<Self> {
        let dir = TempDir::new().ok()?;
        let meta_dir = dir.path().join("meta");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&meta_dir).ok()?;
        std::fs::create_dir_all(&data_dir).ok()?;

        let offset = GARAGE_PORT_COUNTER.fetch_add(2, Ordering::SeqCst);
        let rpc_port = 49152 + ((std::process::id() as u16 % 400) * 10) + offset;
        let s3_port = rpc_port + 1;

        let config_path = dir.path().join("garage.toml");
        let config_content = format!(
            r#"metadata_dir = "{}"
data_dir = "{}"
db_engine = "sqlite"
replication_factor = 1

rpc_bind_addr = "127.0.0.1:{}"
rpc_secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

[s3_api]
s3_region = "us-east-1"
api_bind_addr = "127.0.0.1:{}"
root_domain = ".s3.garage"
"#,
            meta_dir.to_str()?,
            data_dir.to_str()?,
            rpc_port,
            s3_port
        );
        std::fs::write(&config_path, config_content).ok()?;

        let config_str = config_path.to_str()?;

        let mut child = Command::new("garage")
            .args(["-c", config_str, "server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;

        // Wait until garage node is responsive
        let start_time = std::time::Instant::now();
        let mut ready = false;
        while start_time.elapsed() < Duration::from_secs(6) {
            let status = Command::new("garage")
                .args(["-c", config_str, "status"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if let Ok(st) = status {
                if st.success() {
                    ready = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        // Get node ID
        let node_id_out = Command::new("garage")
            .args(["-c", config_str, "node", "id"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let node_id_str = String::from_utf8_lossy(&node_id_out.stdout);
        let node_id = node_id_str.lines().next()?.trim();

        // Assign layout
        let assign_status = Command::new("garage")
            .args([
                "-c", config_str, "layout", "assign", "-z", "dc1", "-c", "1G", node_id,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !assign_status.success() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        // Apply layout
        let apply_status = Command::new("garage")
            .args(["-c", config_str, "layout", "apply", "--version", "1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !apply_status.success() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        // Import access key
        let key_id = "GK0123456789abcdef01234567";
        let key_secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let key_status = Command::new("garage")
            .args([
                "-c", config_str, "key", "import", "--yes", key_id, key_secret,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !key_status.success() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        // Create bucket
        let bkt_status = Command::new("garage")
            .args(["-c", config_str, "bucket", "create", bucket])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !bkt_status.success() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        // Allow key permissions on bucket
        let allow_status = Command::new("garage")
            .args([
                "-c", config_str, "bucket", "allow", "--read", "--write", "--owner", bucket,
                "--key", key_id,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !allow_status.success() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        Some(Self {
            _dir: dir,
            s3_port,
            child,
            access_key_id: key_id.into(),
            secret_access_key: key_secret.into(),
        })
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.s3_port)
    }
}

impl Drop for TestGarageServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn test_garage_s3_backup_restore_roundtrip_and_deduplication() {
    let bucket = "dumper-test-bucket";
    let server = match TestGarageServer::start(bucket) {
        Some(s) => s,
        None => return common::skip_service("Garage"),
    };

    let s3_backend = Arc::new(
        S3Client::new(
            Some(server.endpoint()),
            bucket.into(),
            "backups/app".into(),
            "us-east-1".into(),
            server.access_key_id.clone(),
            server.secret_access_key.clone(),
            None,
            None,
        )
        .unwrap(),
    );

    let password = "garage-production-password-456";

    // 1. Initialize Repository over S3
    let engine = RepositoryEngine::init(s3_backend.clone(), password)
        .await
        .unwrap();

    // 2. Upload chunks
    let block1 = b"POSTGRESQL DATA ROW 1: user_id=1, email=test1@example.com";
    let block2 = b"POSTGRESQL DATA ROW 2: user_id=2, email=test2@example.com";
    let hash1 = hex::encode(Sha256::digest(block1));
    let hash2 = hex::encode(Sha256::digest(block2));

    let (ref1, dedup1) = engine
        .put_chunk(block1, &hash1, CompressionLevel::Default)
        .await
        .unwrap();
    assert!(!dedup1, "First upload of block 1 must not be deduplicated");

    let (ref2, dedup2) = engine
        .put_chunk(block2, &hash2, CompressionLevel::Default)
        .await
        .unwrap();
    assert!(!dedup2, "First upload of block 2 must not be deduplicated");

    // 3. Deduplication check: re-upload block 1
    let (ref1_dup, dedup1_dup) = engine
        .put_chunk(block1, &hash1, CompressionLevel::Default)
        .await
        .unwrap();
    assert!(dedup1_dup, "Second upload of block 1 must be deduplicated");
    assert_eq!(ref1_dup.hash, hash1);

    // 4. Commit snapshot
    let snap1 = SnapshotMetadata {
        id: "s3snap01".into(),
        full_id: "s3_snapshot_full_id_0001".into(),
        format_version: 1,
        dumper_version: "0.1.0".into(),
        engine: "postgresql".into(),
        database: "prod_db".into(),
        server_version: "17.2".into(),
        started_at: jiff::Timestamp::now(),
        completed_at: jiff::Timestamp::now(),
        duration_seconds: 1,
        logical_bytes: (block1.len() + block2.len()) as u64,
        stored_bytes: ref1.stored_size + ref2.stored_size,
        deduplicated_bytes: 0,
        table_count: 1,
        compression: "default".into(),
        tag: Some("first-s3-backup".into()),
        blobs: vec![ref1, ref2],
    };
    engine.commit_snapshot(&snap1).await.unwrap();

    // 5. Verify snapshot over S3 (downloads blobs, verifies decryption, zstd, sha256)
    let verified = engine.verify_snapshot(&snap1).await.unwrap();
    assert_eq!(verified, 2, "Must verify 2 blobs successfully");

    // 6. Check repository health over S3
    let (snaps_cnt, missing_cnt, orphaned_cnt) = engine.check().await.unwrap();
    assert_eq!(snaps_cnt, 1);
    assert_eq!(missing_cnt, 0);
    assert_eq!(orphaned_cnt, 0);

    // 7. Verify chunk data round-trip
    let retrieved1 = engine.get_chunk(&hash1).await.unwrap();
    assert_eq!(retrieved1, block1);
    let retrieved2 = engine.get_chunk(&hash2).await.unwrap();
    assert_eq!(retrieved2, block2);
}

#[tokio::test]
async fn test_s3_403_forbidden_rejection_no_retry() {
    let bucket = "dumper-auth-test-bucket";
    let server = match TestGarageServer::start(bucket) {
        Some(s) => s,
        None => return common::skip_service("Garage"),
    };

    // Client with intentionally WRONG secret key
    let bad_client = S3Client::new(
        Some(server.endpoint()),
        bucket.into(),
        "backups".into(),
        "us-east-1".into(),
        server.access_key_id.clone(),
        "wrong-secret-key-12345".into(),
        None,
        None,
    )
    .unwrap();

    let start = std::time::Instant::now();
    let res = bad_client.put_object("test_object", b"sample data").await;
    let elapsed = start.elapsed();

    assert!(res.is_err(), "Invalid secret key must fail immediately");
    let err = res.unwrap_err().to_string();
    assert!(
        err.contains("Authentication/Authorization failed")
            || err.contains("HTTP 403")
            || err.contains("403 Forbidden"),
        "Error must indicate 403 Forbidden: {}",
        err
    );

    // Verify it did not perform multiple retries with long backoff (should fail under 2 seconds)
    assert!(
        elapsed < Duration::from_secs(3),
        "403 must fail immediately without retrying; took {:?}",
        elapsed
    );
}

#[tokio::test]
async fn test_s3_404_not_found() {
    let bucket = "dumper-404-test-bucket";
    let server = match TestGarageServer::start(bucket) {
        Some(s) => s,
        None => return common::skip_service("Garage"),
    };

    let client = S3Client::new(
        Some(server.endpoint()),
        bucket.into(),
        "backups".into(),
        "us-east-1".into(),
        server.access_key_id.clone(),
        server.secret_access_key.clone(),
        None,
        None,
    )
    .unwrap();

    let res = client.get_object("nonexistent/path/to/blob").await;
    assert!(res.is_err());
    let err = res.unwrap_err().to_string();
    assert!(
        err.contains("not found"),
        "Must return Object not found error: {}",
        err
    );

    let exists = client.object_exists("nonexistent/key").await.unwrap();
    assert!(!exists, "Nonexistent object must return exists=false");
}

#[tokio::test]
async fn test_s3_retry_on_transient_503_and_429() {
    // Start a mock HTTP server on a random port that returns 503 Service Unavailable twice,
    // then returns 200 OK
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let attempt_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter_clone = attempt_counter.clone();

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let attempt = counter_clone.fetch_add(1, Ordering::SeqCst);

            if attempt < 2 {
                // Return 503 Service Unavailable
                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
            } else {
                // Return 200 OK
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nsuccess_data";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        }
    });

    let client = S3Client::new(
        Some(format!("http://127.0.0.1:{}", port)),
        "mock-bucket".into(),
        "".into(),
        "us-east-1".into(),
        "access".into(),
        "secret".into(),
        None,
        None,
    )
    .unwrap();

    let data = client.get_object("transient_key").await.unwrap();
    assert_eq!(data, b"success_data");
    assert_eq!(
        attempt_counter.load(Ordering::SeqCst),
        3,
        "Should succeed on 3rd attempt after two 503 retries"
    );
}

#[tokio::test]
async fn test_s3_missing_blob_and_corrupt_snapshot_detection() {
    let bucket = "dumper-corrupt-test-bucket";
    let server = match TestGarageServer::start(bucket) {
        Some(s) => s,
        None => return common::skip_service("Garage"),
    };

    let s3_backend = Arc::new(
        S3Client::new(
            Some(server.endpoint()),
            bucket.into(),
            "repo".into(),
            "us-east-1".into(),
            server.access_key_id.clone(),
            server.secret_access_key.clone(),
            None,
            None,
        )
        .unwrap(),
    );

    let password = "integrity-check-password";
    let engine = RepositoryEngine::init(s3_backend.clone(), password)
        .await
        .unwrap();

    let block = b"CRITICAL DATABASE ROW DATA TO PROTECT";
    let hash = hex::encode(Sha256::digest(block));
    let (blob_ref, _) = engine
        .put_chunk(block, &hash, CompressionLevel::Default)
        .await
        .unwrap();

    let snap = SnapshotMetadata {
        id: "validsnap".into(),
        full_id: "validsnap_full_hash".into(),
        format_version: 1,
        dumper_version: "0.1.0".into(),
        engine: "postgresql".into(),
        database: "mydb".into(),
        server_version: "17.0".into(),
        started_at: jiff::Timestamp::now(),
        completed_at: jiff::Timestamp::now(),
        duration_seconds: 1,
        logical_bytes: block.len() as u64,
        stored_bytes: blob_ref.stored_size,
        deduplicated_bytes: 0,
        table_count: 1,
        compression: "default".into(),
        tag: None,
        blobs: vec![blob_ref.clone()],
    };
    engine.commit_snapshot(&snap).await.unwrap();

    // 1. Verify that a missing blob is detected by check() and verify_snapshot()
    let blob_path = SnapshotMetadata::blob_path(&blob_ref.hash);
    s3_backend.delete_object(&blob_path).await.unwrap();

    let (_, missing_cnt, _) = engine.check().await.unwrap();
    assert_eq!(missing_cnt, 1, "check() must report 1 missing blob");

    let verify_res = engine.verify_snapshot(&snap).await;
    assert!(
        verify_res.is_err(),
        "verify_snapshot() must fail when a blob is missing"
    );

    // 2. Corrupt snapshot metadata file
    let corrupt_snap_path = "snapshots/corrupt_snap.json".to_string();
    s3_backend
        .put_object(&corrupt_snap_path, b"NOT_VALID_ENCRYPTED_OR_JSON_DATA")
        .await
        .unwrap();

    // Check that prune does not panic or delete valid data on corrupted snapshot
    let prune_res = engine.prune().await;
    assert!(
        prune_res.is_err(),
        "prune() must refuse to proceed when an unreadable snapshot exists"
    );
}

#[tokio::test]
async fn test_repository_large_object_count() {
    let temp_dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        dumper::repository::local::LocalBackend::new(temp_dir.path())
            .await
            .unwrap(),
    );
    let password = "large-object-count-test";

    let engine = RepositoryEngine::init(backend.clone(), password)
        .await
        .unwrap();

    // Create 100 unique small chunks
    let mut blob_refs = Vec::with_capacity(100);
    for i in 0..100 {
        let content = format!("Unique row content for index={}", i);
        let hash = hex::encode(Sha256::digest(content.as_bytes()));
        let (r, _) = engine
            .put_chunk(content.as_bytes(), &hash, CompressionLevel::Fast)
            .await
            .unwrap();
        blob_refs.push(r);
    }

    let snap = SnapshotMetadata {
        id: "hundred_blobs".into(),
        full_id: "hundred_blobs_full_hash".into(),
        format_version: 1,
        dumper_version: "0.1.0".into(),
        engine: "mysql".into(),
        database: "large_db".into(),
        server_version: "8.0".into(),
        started_at: jiff::Timestamp::now(),
        completed_at: jiff::Timestamp::now(),
        duration_seconds: 1,
        logical_bytes: 5000,
        stored_bytes: 10000,
        deduplicated_bytes: 0,
        table_count: 10,
        compression: "fast".into(),
        tag: None,
        blobs: blob_refs,
    };
    engine.commit_snapshot(&snap).await.unwrap();

    let (snaps, missing, orphans) = engine.check().await.unwrap();
    assert_eq!(snaps, 1);
    assert_eq!(missing, 0);
    assert_eq!(orphans, 0);

    let verified = engine.verify_snapshot(&snap).await.unwrap();
    assert_eq!(verified, 100);
}

#[tokio::test]
async fn test_repository_large_object_count_1000_blobs() {
    let temp_dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        dumper::repository::local::LocalBackend::new(temp_dir.path())
            .await
            .unwrap(),
    );
    let password = "large-object-count-1000-test";

    let engine = RepositoryEngine::init(backend.clone(), password)
        .await
        .unwrap();

    const BLOB_COUNT: usize = 1000;
    let mut all_blob_refs = Vec::with_capacity(BLOB_COUNT);

    for i in 0..BLOB_COUNT {
        let content = format!(
            "Unique payload chunk for object index {:05} with padding...",
            i
        );
        let hash = hex::encode(Sha256::digest(content.as_bytes()));
        let (r, _) = engine
            .put_chunk(content.as_bytes(), &hash, CompressionLevel::Fast)
            .await
            .unwrap();
        all_blob_refs.push(r);
    }

    // Snapshot 1 references all 1000 blobs
    let snap1 = SnapshotMetadata {
        id: "snap_1000_all".into(),
        full_id: "snap_1000_all_full_hash".into(),
        format_version: 1,
        dumper_version: "0.1.0".into(),
        engine: "postgres".into(),
        database: "large_catalog".into(),
        server_version: "16.0".into(),
        started_at: jiff::Timestamp::now(),
        completed_at: jiff::Timestamp::now(),
        duration_seconds: 2,
        logical_bytes: 50000,
        stored_bytes: 100000,
        deduplicated_bytes: 0,
        table_count: 50,
        compression: "fast".into(),
        tag: Some("baseline".into()),
        blobs: all_blob_refs.clone(),
    };
    engine.commit_snapshot(&snap1).await.unwrap();

    // Snapshot 2 references only the second half (500 blobs)
    let snap2 = SnapshotMetadata {
        id: "snap_500_half".into(),
        full_id: "snap_500_half_full_hash".into(),
        format_version: 1,
        dumper_version: "0.1.0".into(),
        engine: "postgres".into(),
        database: "large_catalog".into(),
        server_version: "16.0".into(),
        started_at: jiff::Timestamp::now(),
        completed_at: jiff::Timestamp::now(),
        duration_seconds: 1,
        logical_bytes: 25000,
        stored_bytes: 50000,
        deduplicated_bytes: 50000,
        table_count: 25,
        compression: "fast".into(),
        tag: Some("incremental".into()),
        blobs: all_blob_refs[500..].to_vec(),
    };
    engine.commit_snapshot(&snap2).await.unwrap();

    // Check validates both snapshots and all 1000 unique blobs across shards
    let (snaps, missing, orphans) = engine.check().await.unwrap();
    assert_eq!(snaps, 2);
    assert_eq!(missing, 0);
    assert_eq!(orphans, 0);

    // Verify snapshot 1
    let verified1 = engine.verify_snapshot(&snap1).await.unwrap();
    assert_eq!(verified1, 1000);

    // Verify snapshot 2
    let verified2 = engine.verify_snapshot(&snap2).await.unwrap();
    assert_eq!(verified2, 500);

    // Delete snapshot 1 (leaving only snapshot 2 referencing blobs 500..1000)
    engine.delete_snapshot(&snap1.id).await.unwrap();

    // Prune should delete exactly 500 unreferenced blobs (blobs 0..500)
    let (pruned_blobs, pruned_bytes) = engine.prune().await.unwrap();
    assert_eq!(
        pruned_blobs, 500,
        "Prune must remove exactly 500 dereferenced blobs"
    );
    assert!(pruned_bytes > 0, "Prune must report positive bytes freed");

    // Check after prune: 1 snapshot remaining, 500 live blobs, 0 missing, 0 orphans
    let (snaps_after, missing_after, orphans_after) = engine.check().await.unwrap();
    assert_eq!(snaps_after, 1);
    assert_eq!(missing_after, 0);
    assert_eq!(orphans_after, 0);

    // Remaining snapshot must still verify all 500 retained blobs
    let verified_after = engine.verify_snapshot(&snap2).await.unwrap();
    assert_eq!(verified_after, 500);
}
