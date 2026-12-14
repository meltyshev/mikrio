"""Scan committed attachment approvals in the application's own database."""

import base64
import sqlite3
from collections.abc import Callable
from pathlib import Path

from mikrio import S3Store


def scan(
    database: sqlite3.Connection,
    store: S3Store,
    can_read: Callable[[str, str], bool],
) -> None:
    """Use a separate connection to the application's database."""

    if database.in_transaction:
        raise ValueError("scan requires committed approvals")

    rows = database.execute(
        """SELECT delivery_id, object_key, source, byte_length, sha256, accepted
           FROM attachments WHERE store_id = ? AND approved = 1 AND ready = 0
           ORDER BY delivery_id""",
        (store.info.store_id,),
    )

    for job, key, source, length, digest, accepted in rows:
        if not accepted:
            checksum = base64.b64encode(bytes.fromhex(digest)).decode()

            with Path(source).open("rb") as body:
                receipt = store.enqueue_object(
                    bucket=store.info.bucket,
                    key=key,
                    delivery_id=job,
                    content_length=length,
                    checksum_sha256=checksum,
                    body=body,
                )

            with database:
                database.execute(
                    """UPDATE attachments SET accepted = 1
                       WHERE delivery_id = ? AND store_id = ? AND approved = 1
                       AND object_key = ? AND sha256 = ? AND byte_length = ?""",
                    (
                        job,
                        store.info.store_id,
                        key,
                        receipt.sha256,
                        receipt.content_length,
                    ),
                )

        receipt = store.get_delivery(delivery_id=job)

        if (
            receipt.state == "Confirmed"
            and receipt.key == key
            and receipt.sha256 == digest
            and receipt.content_length == length
            and can_read(receipt.bucket, key)
        ):
            with database:
                database.execute(
                    """UPDATE attachments SET ready = 1
                       WHERE delivery_id = ? AND store_id = ? AND approved = 1
                       AND accepted = 1 AND object_key = ? AND sha256 = ?
                       AND byte_length = ? AND ready = 0""",
                    (job, store.info.store_id, key, digest, length),
                )
