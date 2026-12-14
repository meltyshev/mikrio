-- S3 storage format 1.
-- The caller owns the transaction, inserts metadata and maintenance rows,
-- and checks foreign keys before commit. Omit IF NOT EXISTS so collisions fail.

CREATE TABLE store_metadata (
    singleton_id           INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    store_id               BLOB NOT NULL CHECK (length(store_id) = 16),
    owner_account_id       TEXT NOT NULL CHECK (
                               length(CAST(owner_account_id AS BLOB)) = 12
                               AND length(owner_account_id) = 12
                               AND owner_account_id NOT GLOB '*[^0-9]*'),
    canonical_owner_id     TEXT NOT NULL CHECK (
                               length(CAST(canonical_owner_id AS BLOB)) = 64
                               AND length(canonical_owner_id) = 64
                               AND canonical_owner_id NOT GLOB '*[^0-9a-f]*'),
    format_version         INTEGER NOT NULL CHECK (format_version >= 1),
    region                 TEXT NOT NULL CHECK (length(region) > 0),
    shard_count            INTEGER NOT NULL CHECK (shard_count = 256),
    shard_algorithm        TEXT NOT NULL CHECK (shard_algorithm = 'first_byte'),
    continuation_token_key BLOB NOT NULL CHECK (length(continuation_token_key) = 32),
    created_at_ms          INTEGER NOT NULL
) STRICT;

CREATE TABLE cache_metadata (
    singleton_id          INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    partition             TEXT NOT NULL CHECK (partition IN ('aws', 'aws-cn', 'aws-us-gov')),
    authority             TEXT NOT NULL CHECK (length(authority) BETWEEN 1 AND 128),
    bucket                TEXT NOT NULL CHECK (length(bucket) BETWEEN 3 AND 63),
    expected_bucket_owner TEXT NOT NULL CHECK (
                              length(CAST(expected_bucket_owner AS BLOB)) = 12
                              AND length(expected_bucket_owner) = 12
                              AND expected_bucket_owner NOT GLOB '*[^0-9]*'),
    write_mode            TEXT NOT NULL CHECK (write_mode IN ('WriteThrough', 'WriteBack')),
    capacity_bytes        INTEGER NOT NULL CHECK (capacity_bytes > 0),
    min_free_bytes        INTEGER NOT NULL CHECK (min_free_bytes >= 0),
    reserved_bytes        INTEGER NOT NULL DEFAULT 0 CHECK (reserved_bytes >= 0),
    resident_bytes        INTEGER NOT NULL DEFAULT 0 CHECK (resident_bytes >= 0),
    retired_bytes         INTEGER NOT NULL DEFAULT 0 CHECK (retired_bytes >= 0),
    clear_epoch           INTEGER NOT NULL DEFAULT 0 CHECK (clear_epoch >= 0),
    offline_epoch         INTEGER NOT NULL DEFAULT 0 CHECK (offline_epoch BETWEEN 0 AND clear_epoch),
    delivery_sequence     INTEGER NOT NULL DEFAULT 0 CHECK (delivery_sequence >= 0),
    worker_epoch          INTEGER NOT NULL DEFAULT 0 CHECK (worker_epoch >= 0),
    FOREIGN KEY (singleton_id) REFERENCES store_metadata (singleton_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK (capacity_bytes - reserved_bytes - resident_bytes >= retired_bytes)
) STRICT;

CREATE TABLE blobs (
    row_id           INTEGER PRIMARY KEY AUTOINCREMENT CHECK (row_id > 0),
    blob_id          BLOB NOT NULL CHECK (length(blob_id) = 16),
    shard            INTEGER NOT NULL CHECK (shard BETWEEN 0 AND 255),
    state            TEXT NOT NULL CHECK (state IN ('reserved', 'ready', 'deleting')),
    write_kind       TEXT NOT NULL CHECK (write_kind IN ('cache_fill', 'delivery')),
    target_key       BLOB NOT NULL CHECK (length(target_key) BETWEEN 1 AND 1024),
    selector         TEXT NOT NULL CHECK (selector = '' OR
                         (length(selector) <= 128 AND selector GLOB 'bytes=*-*')),
    delivery_id      TEXT CHECK (length(delivery_id) BETWEEN 1 AND 128
                         AND length(CAST(delivery_id AS BLOB)) = length(delivery_id)
                         AND delivery_id NOT GLOB '*[^a-zA-Z0-9_-]*'),
    byte_length      INTEGER NOT NULL CHECK (byte_length BETWEEN 0 AND 5497558138880),
    block_digests    BLOB,
    quarantined      INTEGER NOT NULL DEFAULT 0 CHECK (quarantined IN (0, 1)),
    created_at_ms    INTEGER NOT NULL,
    gc_pending       INTEGER NOT NULL CHECK (gc_pending IN (0, 1)),
    gc_retry_at_ms   INTEGER,
    gc_attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (gc_attempt_count >= 0),
    gc_error_code    TEXT CHECK (gc_error_code = 'CleanupFailed'),
    UNIQUE (blob_id),
    UNIQUE (blob_id, state),
    CHECK (printf('%02X', shard) = substr(hex(blob_id), 1, 2)),
    CHECK ((write_kind = 'cache_fill' AND delivery_id IS NULL AND byte_length <= 5368709120)
        OR (write_kind = 'delivery' AND delivery_id IS NOT NULL AND selector = '')),
    CHECK ((state = 'ready' AND gc_pending = 0 AND (
            (write_kind = 'cache_fill' AND block_digests IS NOT NULL
             AND length(block_digests) = 32 * ((byte_length + 1048575) / 1048576))
            OR (write_kind = 'delivery' AND block_digests IS NULL)))
        OR (state <> 'ready' AND gc_pending = 1 AND block_digests IS NULL)),
    CHECK (gc_pending = 1 OR (
        gc_retry_at_ms IS NULL AND gc_attempt_count = 0 AND gc_error_code IS NULL))
) STRICT;

CREATE INDEX blobs_gc_idx ON blobs (shard, row_id) WHERE gc_pending = 1;
CREATE INDEX blobs_target_idx ON blobs (target_key, state) WHERE write_kind = 'cache_fill';
CREATE UNIQUE INDEX blobs_delivery_id_uq ON blobs (delivery_id)
    WHERE state = 'reserved' AND write_kind = 'delivery';
CREATE UNIQUE INDEX blobs_delivery_key_uq ON blobs (target_key)
    WHERE state = 'reserved' AND write_kind = 'delivery';

-- Every state change transfers the same charge. Only final GC releases it.
CREATE TRIGGER blobs_reserve AFTER INSERT ON blobs BEGIN
    SELECT RAISE(ABORT, 'expected reservation') WHERE NEW.state <> 'reserved';
    UPDATE cache_metadata SET reserved_bytes = reserved_bytes + NEW.byte_length
    WHERE singleton_id = 1;
END;

CREATE TRIGGER blobs_transfer AFTER UPDATE OF state, byte_length ON blobs BEGIN
    SELECT RAISE(ABORT, 'invalid blob transition')
    WHERE OLD.byte_length <> NEW.byte_length OR OLD.state = 'deleting'
       OR NEW.state = 'reserved' OR OLD.state = NEW.state;
    UPDATE cache_metadata
    SET reserved_bytes = reserved_bytes - (OLD.state = 'reserved') * OLD.byte_length,
        resident_bytes = resident_bytes + ((NEW.state = 'ready') - (OLD.state = 'ready')) * OLD.byte_length,
        retired_bytes = retired_bytes + (NEW.state = 'deleting') * OLD.byte_length
    WHERE singleton_id = 1;
END;

CREATE TRIGGER blobs_reclaim AFTER DELETE ON blobs BEGIN
    SELECT RAISE(ABORT, 'expected retirement') WHERE OLD.state <> 'deleting';
    UPDATE cache_metadata SET retired_bytes = retired_bytes - OLD.byte_length
    WHERE singleton_id = 1;
END;

CREATE TABLE cache_keys (
    key         BLOB PRIMARY KEY NOT NULL CHECK (length(key) BETWEEN 1 AND 1024),
    epoch       INTEGER NOT NULL CHECK (epoch > 0),
    mutation_id BLOB CHECK (length(mutation_id) = 16),
    uncertain   INTEGER NOT NULL DEFAULT 0 CHECK (uncertain IN (0, 1)),
    incumbent   INTEGER NOT NULL DEFAULT 0 CHECK (incumbent IN (0, 1))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX cache_keys_mutation_uq ON cache_keys (mutation_id) WHERE mutation_id IS NOT NULL;

-- A NULL response requires validation before reuse, even if the bytes remain.
CREATE TABLE cache_entries (
    row_id          INTEGER PRIMARY KEY AUTOINCREMENT CHECK (row_id > 0),
    key             BLOB NOT NULL CHECK (length(key) BETWEEN 1 AND 1024),
    selector        TEXT NOT NULL,
    blob_id         BLOB NOT NULL UNIQUE,
    state           TEXT NOT NULL DEFAULT 'ready' CHECK (state = 'ready'),
    total_length    INTEGER NOT NULL CHECK (total_length >= 0),
    first_byte      INTEGER NOT NULL CHECK (first_byte >= 0),
    end_byte        INTEGER NOT NULL CHECK (end_byte BETWEEN first_byte AND total_length),
    etag            TEXT NOT NULL CHECK (length(etag) BETWEEN 2 AND 1024),
    version_id      TEXT CHECK (length(version_id) BETWEEN 1 AND 1024),
    checksums_json  TEXT NOT NULL CHECK (length(CAST(checksums_json AS BLOB)) <= 4096),
    response_json   TEXT CHECK (length(CAST(response_json AS BLOB)) <= 262144),
    validated_epoch INTEGER NOT NULL CHECK (validated_epoch >= 0),
    last_used       INTEGER NOT NULL CHECK (last_used > 0),
    UNIQUE (key, selector),
    FOREIGN KEY (blob_id, state) REFERENCES blobs (blob_id, state)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK ((selector = '' AND first_byte = 0 AND end_byte = total_length)
        OR (length(selector) <= 128 AND selector GLOB 'bytes=*-*' AND first_byte < end_byte))
) STRICT;

CREATE INDEX cache_entries_lru_idx ON cache_entries (last_used, row_id);
CREATE INDEX cache_entries_complete_idx ON cache_entries (key)
    WHERE selector = '' AND response_json IS NOT NULL;

-- Pins own their snapshots independently of the current online mapping.
CREATE TABLE cache_pins (
    key           BLOB PRIMARY KEY NOT NULL CHECK (length(key) BETWEEN 1 AND 1024),
    blob_id       BLOB NOT NULL UNIQUE,
    state         TEXT NOT NULL DEFAULT 'ready' CHECK (state = 'ready'),
    response_json TEXT NOT NULL CHECK (length(CAST(response_json AS BLOB)) <= 262144),
    FOREIGN KEY (blob_id, state) REFERENCES blobs (blob_id, state)
        ON UPDATE RESTRICT ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;

CREATE TABLE deliveries (
    delivery_id       TEXT PRIMARY KEY NOT NULL CHECK (length(delivery_id) BETWEEN 1 AND 128
                          AND length(CAST(delivery_id AS BLOB)) = length(delivery_id)
                          AND delivery_id NOT GLOB '*[^a-zA-Z0-9_-]*'),
    key               BLOB NOT NULL UNIQUE CHECK (length(key) BETWEEN 1 AND 1024),
    accepted_sequence INTEGER NOT NULL UNIQUE CHECK (accepted_sequence > 0),
    terminal_sequence INTEGER CHECK (terminal_sequence > accepted_sequence),
    state             TEXT NOT NULL CHECK (state IN ('Pending', 'Uploading', 'RetryScheduled',
                          'Uncertain', 'Blocked', 'Conflict', 'Confirmed', 'Discarded')),
    blob_id           BLOB,
    blob_state        TEXT NOT NULL DEFAULT 'ready' CHECK (blob_state = 'ready'),
    byte_length       INTEGER NOT NULL CHECK (byte_length BETWEEN 0 AND 5497558138880),
    sha256            BLOB NOT NULL CHECK (length(sha256) = 32),
    token             BLOB NOT NULL UNIQUE CHECK (length(token) = 32),
    representation    BLOB NOT NULL CHECK (length(representation) BETWEEN 1 AND 65536),
    part_bytes        INTEGER NOT NULL CHECK (part_bytes BETWEEN 5242880 AND 5368709120),
    local_algorithm   TEXT NOT NULL CHECK (local_algorithm IN (
                          'CRC32', 'CRC32C', 'CRC64NVME', 'SHA1', 'SHA256')),
    local_checksum    TEXT NOT NULL CHECK (length(local_checksum) BETWEEN 8 AND 50),
    accepted_at_ms    INTEGER NOT NULL,
    updated_at_ms     INTEGER NOT NULL,
    next_attempt_ms   INTEGER,
    attempts          INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4294967295),
    worker_epoch      INTEGER CHECK (worker_epoch > 0),
    uncertain         INTEGER NOT NULL DEFAULT 0 CHECK (uncertain IN (0, 1)),
    last_error_code   TEXT CHECK (length(last_error_code) BETWEEN 1 AND 128),
    proof             TEXT CHECK (proof IN ('Put', 'Complete', 'Get')),
    composite_sha256  TEXT CHECK (length(composite_sha256) BETWEEN 46 AND 50),
    request_id        TEXT CHECK (length(request_id) BETWEEN 1 AND 256),
    etag              TEXT CHECK (length(etag) BETWEEN 2 AND 1024),
    version_id        TEXT CHECK (length(version_id) BETWEEN 1 AND 1024),
    orphan_risk       INTEGER NOT NULL DEFAULT 0 CHECK (orphan_risk IN (0, 1)),
    FOREIGN KEY (blob_id, blob_state) REFERENCES blobs (blob_id, state)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK (byte_length <= part_bytes * 10000),
    CHECK ((terminal_sequence IS NOT NULL) = (state IN ('Confirmed', 'Discarded'))),
    CHECK ((blob_id IS NULL) = (terminal_sequence IS NOT NULL)),
    CHECK ((state = 'Confirmed') = (proof IS NOT NULL)),
    CHECK ((state = 'Confirmed') = (etag IS NOT NULL)),
    CHECK ((proof IS 'Complete') = (composite_sha256 IS NOT NULL)),
    CHECK ((state = 'Uploading') = (worker_epoch IS NOT NULL)),
    CHECK (uncertain = 0 OR state IN ('Uploading', 'Uncertain')),
    CHECK (state <> 'Uncertain' OR uncertain = 1),
    CHECK (state NOT IN ('Pending', 'RetryScheduled') OR next_attempt_ms IS NOT NULL),
    CHECK (next_attempt_ms IS NULL OR state IN ('Pending', 'RetryScheduled', 'Uncertain'))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX deliveries_blob_id_uq ON deliveries (blob_id) WHERE blob_id IS NOT NULL;
CREATE UNIQUE INDEX deliveries_terminal_sequence_uq ON deliveries (terminal_sequence)
    WHERE terminal_sequence IS NOT NULL;
CREATE INDEX deliveries_state_idx ON deliveries (state, accepted_sequence);
CREATE INDEX deliveries_open_idx ON deliveries (accepted_sequence) WHERE terminal_sequence IS NULL;
CREATE INDEX deliveries_due_idx ON deliveries (next_attempt_ms, accepted_sequence)
    WHERE next_attempt_ms IS NOT NULL;
CREATE INDEX deliveries_visible_idx ON deliveries (key)
    WHERE terminal_sequence IS NULL AND state <> 'Conflict';

CREATE TABLE delivery_attempts (
    delivery_id    TEXT NOT NULL,
    attempt        INTEGER NOT NULL CHECK (attempt BETWEEN 1 AND 4294967295),
    worker_epoch   INTEGER NOT NULL CHECK (worker_epoch > 0),
    started_at_ms  INTEGER NOT NULL,
    create_ms      INTEGER,
    dispatch       TEXT CHECK (dispatch IN ('Put', 'Create', 'Complete')),
    dispatched_ms  INTEGER,
    proof_reads    INTEGER NOT NULL DEFAULT 0 CHECK (proof_reads BETWEEN 0 AND 4294967295),
    part_requests  INTEGER NOT NULL DEFAULT 0 CHECK (part_requests >= 0),
    PRIMARY KEY (delivery_id, attempt),
    FOREIGN KEY (delivery_id) REFERENCES deliveries (delivery_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK ((dispatch IS NULL) = (dispatched_ms IS NULL))
) STRICT, WITHOUT ROWID;

-- An upload belongs to one submission even after it has been superseded.
CREATE TABLE delivery_uploads (
    upload_id     TEXT PRIMARY KEY NOT NULL CHECK (length(upload_id) BETWEEN 1 AND 1024),
    delivery_id   TEXT NOT NULL,
    attempt       INTEGER NOT NULL,
    cleanup_at_ms INTEGER,
    frozen        INTEGER NOT NULL DEFAULT 0 CHECK (frozen IN (0, 1)),
    UNIQUE (delivery_id, attempt),
    FOREIGN KEY (delivery_id, attempt) REFERENCES delivery_attempts (delivery_id, attempt)
        ON UPDATE RESTRICT ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX delivery_uploads_active_uq ON delivery_uploads (delivery_id)
    WHERE cleanup_at_ms IS NULL;
CREATE INDEX delivery_uploads_cleanup_idx ON delivery_uploads (cleanup_at_ms)
    WHERE cleanup_at_ms IS NOT NULL;

-- Readers load digests one part at a time. Retired blobs keep their part
-- boundaries and digests until the last reader releases its guard.
CREATE TABLE delivery_parts (
    blob_id       BLOB NOT NULL,
    part_number   INTEGER NOT NULL CHECK (part_number BETWEEN 1 AND 10000),
    byte_offset   INTEGER NOT NULL CHECK (byte_offset >= 0),
    byte_length   INTEGER NOT NULL CHECK (byte_length BETWEEN 0 AND 5368709120),
    sha256        BLOB NOT NULL CHECK (length(sha256) = 32),
    block_digests BLOB NOT NULL CHECK (length(block_digests) = 32 * ((byte_length + 1048575) / 1048576)),
    upload_id     TEXT,
    sent_attempt  INTEGER CHECK (sent_attempt BETWEEN 1 AND 4294967295),
    etag          TEXT CHECK (length(etag) BETWEEN 2 AND 1024),
    PRIMARY KEY (blob_id, part_number),
    FOREIGN KEY (blob_id) REFERENCES blobs (blob_id)
        ON UPDATE RESTRICT ON DELETE CASCADE,
    FOREIGN KEY (upload_id) REFERENCES delivery_uploads (upload_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK (byte_offset <= 5497558138880 - byte_length),
    CHECK (etag IS NULL OR sent_attempt IS NOT NULL),
    CHECK (sent_attempt IS NULL OR upload_id IS NOT NULL)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX delivery_parts_upload_uq ON delivery_parts (upload_id, part_number)
    WHERE upload_id IS NOT NULL;

CREATE TABLE local_uploads (
    upload_id      TEXT PRIMARY KEY NOT NULL CHECK (length(CAST(upload_id AS BLOB)) = 58),
    key            BLOB NOT NULL UNIQUE CHECK (length(key) BETWEEN 1 AND 1024),
    representation BLOB NOT NULL CHECK (length(representation) BETWEEN 1 AND 65536),
    algorithm      TEXT NOT NULL CHECK (algorithm IN ('CRC32', 'CRC32C', 'CRC64NVME', 'SHA1', 'SHA256')),
    composite      INTEGER NOT NULL CHECK (composite IN (0, 1)),
    explicit       INTEGER NOT NULL CHECK (explicit IN (0, 1)),
    initiated_ms   INTEGER NOT NULL,
    revision       INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    delivery_id    TEXT UNIQUE,
    manifest       BLOB CHECK (length(manifest) = 32),
    FOREIGN KEY (delivery_id) REFERENCES deliveries (delivery_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    CHECK (explicit = 1 OR algorithm = 'CRC64NVME'),
    CHECK (algorithm <> 'CRC64NVME' OR composite = 0),
    CHECK (algorithm NOT IN ('SHA1', 'SHA256') OR composite = 1),
    CHECK ((delivery_id IS NULL) = (manifest IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX local_uploads_active_idx ON local_uploads (key) WHERE delivery_id IS NULL;

-- Parts use the bounded single-file block layout, with an independent owner.
CREATE TABLE local_parts (
    upload_id    TEXT NOT NULL,
    part_number  INTEGER NOT NULL CHECK (part_number BETWEEN 1 AND 10000),
    blob_id      BLOB NOT NULL UNIQUE,
    state        TEXT NOT NULL DEFAULT 'ready' CHECK (state = 'ready'),
    etag         TEXT NOT NULL CHECK (length(etag) = 34),
    checksum     TEXT NOT NULL CHECK (length(checksum) BETWEEN 8 AND 44),
    modified_ms  INTEGER NOT NULL,
    PRIMARY KEY (upload_id, part_number),
    FOREIGN KEY (upload_id) REFERENCES local_uploads (upload_id)
        ON UPDATE RESTRICT ON DELETE RESTRICT,
    FOREIGN KEY (blob_id, state) REFERENCES blobs (blob_id, state)
        ON UPDATE RESTRICT ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;

-- Both reads and lists use the same precedence. Only priority zero is
-- eligible online. A damaged submission still fences reads of the origin.
CREATE VIEW local_objects (key, blob_id, priority) AS
    SELECT key, blob_id, 0 FROM deliveries
    WHERE terminal_sequence IS NULL AND state <> 'Conflict'
      AND (SELECT write_mode FROM cache_metadata) = 'WriteBack'
    UNION ALL SELECT key, blob_id, 1 FROM cache_pins
    UNION ALL SELECT key, blob_id, 2 FROM cache_entries e
    WHERE selector = '' AND response_json IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM cache_keys WHERE key = e.key AND (mutation_id IS NOT NULL OR uncertain))
      AND NOT EXISTS (SELECT 1 FROM deliveries WHERE key = e.key AND uncertain);

CREATE TABLE maintenance_sweeps (
    task          TEXT NOT NULL CHECK (task = 'gc_blobs'),
    shard         INTEGER NOT NULL CHECK (shard BETWEEN 0 AND 255),
    generation    BLOB NOT NULL CHECK (length(generation) = 16),
    cursor_row_id INTEGER NOT NULL CHECK (cursor_row_id >= 0),
    upper_row_id  INTEGER NOT NULL CHECK (upper_row_id >= cursor_row_id),
    started_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task, shard)
) STRICT, WITHOUT ROWID;
