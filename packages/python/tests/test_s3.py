"""Installed S3 facade checks that never contact AWS or need boto3."""

import tempfile
import unittest
from pathlib import Path

from mikrio import CacheStats, S3Store, S3StoreInfo, StorageError, Store


class S3StoreTests(unittest.TestCase):
    def test_scoped_reads_and_detached_facts(self) -> None:
        with tempfile.TemporaryDirectory() as work:
            directory = Path(work) / "cache"

            with S3Store.open(
                directory=directory,
                bucket="field-photos",
                region="eu-west-1",
                expected_bucket_owner="012345678901",
                profile="no-credentials-on-open",
                capacity_bytes=1 << 20,
                min_free_bytes=0,
            ) as store:
                info = store.info
                self.assertIsInstance(info, S3StoreInfo)
                self.assertEqual(info.bucket, "field-photos")
                self.assertEqual(info.capacity_bytes, 1 << 20)
                self.assertEqual(info.min_free_bytes, 0)
                self.assertEqual(info.freshness, "Strict")
                self.assertEqual(info.write_mode, "WriteThrough")
                self.assertFalse(info.offline)
                self.assertIsNone(info.ttl_seconds)
                self.assertEqual(store.clear_cache().entries_removed, 0)
                self.assertEqual(store.get_cache_stats().pinned_bytes, 0)

                with self.assertRaises(StorageError) as rejected:
                    store.head_bucket(bucket="unrelated-bucket")

                self.assertEqual(rejected.exception.code, "AccessDenied")
                self.assertIsNone(rejected.exception.remote_status)
                self.assertIsNone(rejected.exception.mutation_outcome)

                with self.assertRaises(StorageError) as unsupported:
                    store.get_object(bucket=info.bucket, key="preview", part_number=1)

                self.assertEqual(unsupported.exception.code, "UnsupportedOperation")

                for operation in (
                    store.delete_object,
                    store.pin_object,
                    store.unpin_object,
                    store.evict_object,
                    store.create_multipart_upload,
                ):
                    with self.assertRaises(StorageError) as denied:
                        operation(bucket="another-bucket", key="wrong")

                    self.assertEqual(denied.exception.code, "AccessDenied")
                    self.assertEqual(denied.exception.mutation_outcome, "NotCommitted")

                with self.assertRaises(StorageError) as private:
                    store.listen(host="0.0.0.0")

                self.assertEqual(private.exception.code, "InvalidArgument")
                stats = store.get_cache_stats()

            self.assertIsInstance(stats, CacheStats)
            self.assertEqual(stats.remote_requests, 0)
            self.assertEqual(store.info.store_id, info.store_id)
            store.close()

            with self.assertRaises(StorageError) as closed:
                store.get_cache_stats()

            self.assertEqual(closed.exception.code, "StoreClosed")

            with self.assertRaises(StorageError) as wrong:
                Store.open(directory=directory)

            self.assertEqual(wrong.exception.code, "InvalidStoreDirectory")

            self.assertNotIn(
                "no-credentials-on-open", (directory / "store.json").read_text()
            )

    def test_delivery_survives_the_producer_and_requires_an_explicit_worker(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as work:
            directory = Path(work) / "cache"

            def connect() -> S3Store:
                return S3Store.open(
                    directory=directory,
                    bucket="field-photos",
                    region="eu-west-1",
                    expected_bucket_owner="012345678901",
                    min_free_bytes=0,
                )

            with connect() as store:
                with store.start_delivery():
                    with self.assertRaises(StorageError) as busy:
                        store.start_delivery()

                    self.assertEqual(busy.exception.code, "StoreBusy")

                receipt = store.enqueue_object(
                    bucket=store.info.bucket,
                    key="originals/42",
                    delivery_id="photo-42",
                    content_length=4,
                    body=[b"ab", b"cd"],
                )

                self.assertEqual(receipt.state, "Pending")
                self.assertEqual(store.get_cache_stats().delivery_bytes, 4)

            with connect() as store:
                page = store.list_deliveries(state="Pending", max_results=1)
                self.assertEqual(page.items[0].sha256, receipt.sha256)
                self.assertIsNone(page.next_continuation_token)
                self.assertTrue(store.flush_deliveries(timeout_ms=1).timed_out)

                with store.get_delivery_body(delivery_id="photo-42") as body:
                    self.assertEqual(body.read_all(max_bytes=4), b"abcd")

                self.assertEqual(
                    store.retry_delivery(delivery_id="photo-42").attempts, 0
                )

                result = store.discard_delivery(
                    delivery_id="photo-42", sha256=receipt.sha256
                )

                self.assertEqual(result.state, "Discarded")

                self.assertFalse(
                    store.get_delivery(delivery_id="photo-42").local_available
                )

                self.assertTrue(store.flush_deliveries(timeout_ms=1).complete)
                self.assertEqual(store.get_cache_stats().remote_requests, 0)

    def test_invalid_budget_precedes_directory_creation(self) -> None:
        with tempfile.TemporaryDirectory() as work:
            directory = Path(work) / "cache"

            with self.assertRaises(TypeError):
                S3Store.open(
                    directory=directory,
                    bucket="field-photos",
                    region="eu-west-1",
                    expected_bucket_owner="012345678901",
                    capacity_bytes=True,
                )

            self.assertFalse(directory.exists())

    def test_ttl_requires_a_positive_integer_and_is_local_to_the_open(self) -> None:
        with tempfile.TemporaryDirectory() as work:
            directory = Path(work) / "cache"

            with self.assertRaises(StorageError):
                S3Store.open(
                    directory=directory,
                    bucket="field-photos",
                    region="eu-west-1",
                    expected_bucket_owner="012345678901",
                    freshness="Ttl",
                )

            with self.assertRaises(StorageError) as offline:
                S3Store.open(
                    directory=directory,
                    bucket="field-photos",
                    region="eu-west-1",
                    expected_bucket_owner="012345678901",
                    offline=True,
                    freshness="Strict",
                )

            self.assertEqual(offline.exception.code, "InvalidArgument")
            self.assertFalse(directory.exists())

            with S3Store.open(
                directory=directory,
                bucket="field-photos",
                region="eu-west-1",
                expected_bucket_owner="012345678901",
                freshness="Ttl",
                ttl_seconds=30,
            ) as store:
                self.assertEqual(store.info.freshness, "Ttl")
                self.assertEqual(store.info.ttl_seconds, 30)
