#![forbid(unsafe_code)]

use hyperdrive_rs::{Error, Hyperdrive, PutOptions, ReadOptions, WriteOptions};

#[tokio::test]
async fn rejected_sixty_fifth_map_preserves_disk_file_across_reopen_and_retry() {
    // Recovery must find these bytes locally, without waiting for replication.
    let local_read = ReadOptions {
        wait: false,
        timeout_ms: 0,
    };
    for (last_write, content_length) in [(b"x".as_slice(), 1u64), (b"y".as_slice(), 2)] {
        let temp = tempfile::tempdir().unwrap();
        let (original, original_version, key, content_key) = {
            let drive = Hyperdrive::create(temp.path()).await.unwrap();
            let original = drive.put("/x", b"x", PutOptions::default()).await.unwrap();
            let original_version = drive.version().await.unwrap();
            let key = drive.key();
            let content_key = drive.content_key();
            let mut writer = drive
                .create_write_stream_with_options(
                    "/x",
                    WriteOptions {
                        dedup: true,
                        ..WriteOptions::default()
                    },
                )
                .await
                .unwrap();
            // Reuse the real 64-map boundary: 8192 references per map,
            // then one extra reference. Only the y case appends content.
            for _ in 0..524_288 {
                writer.write(b"x").await.unwrap();
            }
            writer.write(last_write).await.unwrap();
            assert_eq!(drive.content_core().length().await.unwrap(), content_length);
            let result = writer.finish().await;
            assert!(matches!(
                result,
                Err(Error::InvalidBlockMap(message)) if message == "block map is too large"
            ));
            assert_eq!(drive.version().await.unwrap(), original_version);
            assert_eq!(
                drive.entry("/x", false).await.unwrap().as_ref(),
                Some(&original)
            );
            assert_eq!(
                drive.get_with_options("/x", local_read).await.unwrap().unwrap(),
                b"x"
            );
            // finish consumes the writer and its borrowed drive clone.
            // Close the owning drive, then drop it before reopening.
            drive.close().await.unwrap();
            drop(drive);
            (original, original_version, key, content_key)
        };

        let (replacement, replacement_version) = {
            let drive = Hyperdrive::create(temp.path()).await.unwrap();
            assert_eq!(drive.key(), key);
            assert_eq!(drive.content_key(), content_key);
            assert_eq!(drive.version().await.unwrap(), original_version);
            assert_eq!(
                drive.entry("/x", false).await.unwrap().as_ref(),
                Some(&original)
            );
            assert_eq!(
                drive.get_with_options("/x", local_read).await.unwrap().unwrap(),
                b"x"
            );
            // Unreachable y content is allowed; rejection must preserve
            // the published file, not roll back the entire content log.
            let replacement = drive
                .put_with_write_options(
                    "/x",
                    b"recovered",
                    WriteOptions {
                        dedup: true,
                        ..WriteOptions::default()
                    },
                )
                .await
                .unwrap();
            let replacement_version = drive.version().await.unwrap();
            assert!(replacement_version > original_version);
            assert_eq!(
                drive.entry("/x", false).await.unwrap().as_ref(),
                Some(&replacement)
            );
            assert_eq!(
                drive.get_with_options("/x", local_read).await.unwrap().unwrap(),
                b"recovered"
            );
            drive.close().await.unwrap();
            drop(drive);
            (replacement, replacement_version)
        };

        {
            let drive = Hyperdrive::create(temp.path()).await.unwrap();
            assert_eq!(drive.key(), key);
            assert_eq!(drive.content_key(), content_key);
            assert_eq!(drive.version().await.unwrap(), replacement_version);
            assert_eq!(
                drive.entry("/x", false).await.unwrap().as_ref(),
                Some(&replacement)
            );
            assert_eq!(
                drive.get_with_options("/x", local_read).await.unwrap().unwrap(),
                b"recovered"
            );
            drive.close().await.unwrap();
            drop(drive);
        }
        temp.close().unwrap();
    }
}
