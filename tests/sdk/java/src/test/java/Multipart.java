import static org.junit.jupiter.api.Assertions.*;

import java.nio.ByteBuffer;
import java.util.Arrays;
import java.util.Base64;
import java.util.concurrent.Executors;
import java.util.zip.CRC32;
import software.amazon.awssdk.core.sync.RequestBody;
import software.amazon.awssdk.services.s3.S3Client;
import software.amazon.awssdk.services.s3.model.ChecksumAlgorithm;
import software.amazon.awssdk.services.s3.model.ChecksumType;
import software.amazon.awssdk.services.s3.model.CompleteMultipartUploadRequest;
import software.amazon.awssdk.services.s3.model.CompletedPart;

final class Multipart {
  private static final String BUCKET = "photos";
  private static final String KEY = "video.mp4";

  private static String create(S3Client client) {
    return client.createMultipartUpload(r -> r.bucket(BUCKET).key(KEY)
        .checksumAlgorithm(ChecksumAlgorithm.CRC32).checksumType(ChecksumType.COMPOSITE)).uploadId();
  }

  private static CompletedPart upload(S3Client client, String id, int number, byte[] bytes) {
    var part = client.uploadPart(r -> r.bucket(BUCKET).key(KEY).uploadId(id)
        .partNumber(number).checksumAlgorithm(ChecksumAlgorithm.CRC32), RequestBody.fromBytes(bytes));

    var crc = new CRC32();
    crc.update(bytes);
    byte[] digest = ByteBuffer.allocate(4).putInt((int) crc.getValue()).array();
    assertEquals(Base64.getEncoder().encodeToString(digest), part.checksumCRC32());

    return CompletedPart.builder().partNumber(number).eTag(part.eTag())
        .checksumCRC32(part.checksumCRC32()).build();
  }

  static void complete(S3Client client, S3Client reader) throws Exception {
    String id = create(client);
    int size = 5 << 20;
    byte[] body = new byte[2 * size + 1];
    Arrays.fill(body, 0, size, (byte) 1);
    Arrays.fill(body, size, 2 * size, (byte) 2);
    body[2 * size] = 3;

    try (var pool = Executors.newVirtualThreadPerTaskExecutor()) {
      var first = pool.submit(() -> upload(client, id, 1, Arrays.copyOf(body, size)));
      var second = upload(client, id, 2, Arrays.copyOfRange(body, size, 2 * size));
      var one = first.get();

      for (int attempt = 0; attempt < 2; attempt++) {
        Consumer.rejected(503, "SlowDown", () -> upload(client, id, 3, new byte[] {3}));
      }

      var third = upload(client, id, 3, new byte[] {3});

      var request = CompleteMultipartUploadRequest.builder().bucket(BUCKET).key(KEY)
          .uploadId(id).multipartUpload(parts -> parts.parts(one, second, third)).build();

      Consumer.lost(() -> client.completeMultipartUpload(request));
      assertArrayEquals(body, reader.getObjectAsBytes(r -> r.bucket(BUCKET).key(KEY)).asByteArray());
      assertTrue(reader.listMultipartUploads(r -> r.bucket(BUCKET)).uploads().isEmpty());
      Consumer.rejected(404, "NoSuchUpload", () -> client.completeMultipartUpload(request));
      assertArrayEquals(body, reader.getObjectAsBytes(r -> r.bucket(BUCKET).key(KEY)).asByteArray());
    }
  }

  static void lostParts(S3Client client) {
    Consumer.lost(() -> create(client));
    var pending = client.listMultipartUploads(r -> r.bucket(BUCKET)).uploads();
    assertEquals(1, pending.size());
    assertEquals(KEY, pending.getFirst().key());
    client.abortMultipartUpload(r -> r.bucket(BUCKET).key(KEY).uploadId(pending.getFirst().uploadId()));
    assertTrue(client.listMultipartUploads(r -> r.bucket(BUCKET)).uploads().isEmpty());

    String id = create(client);
    Consumer.lost(() -> upload(client, id, 1, new byte[] {1}));
    var parts = client.listParts(r -> r.bucket(BUCKET).key(KEY).uploadId(id)).parts();
    assertEquals(1, parts.size());
    assertEquals(1, parts.getFirst().size());
    Consumer.missing(client, KEY);

    var replacement = upload(client, id, 1, new byte[] {2, 3});
    var stored = client.listParts(r -> r.bucket(BUCKET).key(KEY).uploadId(id)).parts();
    assertEquals(1, stored.size());
    assertEquals(2, stored.getFirst().size());
    assertEquals(replacement.eTag(), stored.getFirst().eTag());
    Consumer.missing(client, KEY);
    client.abortMultipartUpload(r -> r.bucket(BUCKET).key(KEY).uploadId(id));
    assertTrue(client.listMultipartUploads(r -> r.bucket(BUCKET)).uploads().isEmpty());
  }
}
