import static org.junit.jupiter.api.Assertions.*;

import java.io.ByteArrayInputStream;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;
import software.amazon.awssdk.core.sync.RequestBody;
import software.amazon.awssdk.services.s3.S3Client;
import software.amazon.awssdk.services.s3.model.ChecksumAlgorithm;
import software.amazon.awssdk.services.s3.model.ObjectIdentifier;
import software.amazon.awssdk.services.s3.model.Tag;
import software.amazon.awssdk.transfer.s3.S3TransferManager;

final class Integrity {
  private static final String BUCKET = "photos";

  static void check(Connection connection, S3Client writer, S3Client reader) throws Exception {
    String key = "objects/a";

    var put = writer.putObject(r -> r.bucket(BUCKET).key(key).checksumAlgorithm(ChecksumAlgorithm.CRC32),
        RequestBody.fromString("abcdef"));

    assertEquals("S4457w==", put.checksumCRC32());

    Consumer.rejected(400, "BadDigest", () -> writer.putObject(
        r -> r.bucket(BUCKET).key(key).checksumCRC32("AAAAAA=="), RequestBody.fromString("changed")));

    assertEquals("abcdef", reader.getObjectAsBytes(r -> r.bucket(BUCKET).key(key)).asUtf8String());

    var range = reader.getObjectAsBytes(r -> r.bucket(BUCKET).key(key).range("bytes=1-3"));
    assertEquals("bcd", range.asUtf8String());

    writer.putObject(r -> r.bucket(BUCKET).key("objects/b"), RequestBody.empty());
    String copy = "objects/c/leaf";
    writer.copyObject(r -> r.sourceBucket(BUCKET).sourceKey(key).destinationBucket(BUCKET).destinationKey(copy));
    var tag = Tag.builder().key("kind").value("copy").build();
    writer.putObjectTagging(r -> r.bucket(BUCKET).key(copy).tagging(tags -> tags.tagSet(tag)));
    assertEquals(List.of(tag), reader.getObjectTagging(r -> r.bucket(BUCKET).key(copy)).tagSet());

    var keys = new ArrayList<String>();

    for (var page : reader.listObjectsV2Paginator(r -> r.bucket(BUCKET)
        .prefix("objects/").delimiter("/").maxKeys(1))) {
      page.contents().forEach(object -> keys.add(object.key()));
      page.commonPrefixes().forEach(prefix -> keys.add(prefix.prefix()));
      assertTrue(keys.size() <= 3);
    }

    assertEquals(List.of(key, "objects/b", "objects/c/"), keys);

    var result = writer.deleteObjects(r -> r.bucket(BUCKET).delete(d -> d.objects(
        ObjectIdentifier.builder().key(key).eTag("\"stale\"").build(),
        ObjectIdentifier.builder().key("objects/b").build())));

    assertEquals(1, result.errors().size());
    assertEquals("PreconditionFailed", result.errors().getFirst().code());
    assertEquals(1, result.deleted().size());
    assertEquals("objects/b", result.deleted().getFirst().key());

    byte[] body = "uneven".repeat(1_500_001).getBytes(java.nio.charset.StandardCharsets.UTF_8);

    try (var source = new ByteArrayInputStream(body) {
      @Override
      public synchronized int read(byte[] buffer, int offset, int length) {
        return super.read(buffer, offset, Math.min(8191, length));
      }
    }) {
      writer.putObject(r -> r.bucket(BUCKET).key("stream"), RequestBody.fromInputStream(source, body.length));
      assertArrayEquals(body, reader.getObjectAsBytes(r -> r.bucket(BUCKET).key("stream")).asByteArray());
    }

    try (var async = connection.asyncClient();
         var transfers = S3TransferManager.builder().s3Client(async).build()) {
      var file = Files.createTempFile("upload", ".bin");

      try {
        Files.write(file, body);
        transfers.uploadFile(r -> r.source(file)
            .putObjectRequest(putRequest -> putRequest.bucket(BUCKET).key("transfer")))
            .completionFuture().join();

        Files.delete(file);
        transfers.downloadFile(r -> r.destination(file)
            .getObjectRequest(get -> get.bucket(BUCKET).key("transfer")))
            .completionFuture().join();

        assertArrayEquals(body, Files.readAllBytes(file));
      } finally {
        Files.deleteIfExists(file);
      }
    }
  }
}
