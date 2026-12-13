import static org.junit.jupiter.api.Assertions.*;

import com.google.gson.Gson;
import com.google.gson.JsonObject;
import java.io.EOFException;
import java.io.InputStreamReader;
import java.net.SocketException;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CyclicBarrier;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import org.apache.hc.core5.http.NoHttpResponseException;
import org.junit.jupiter.api.function.Executable;
import software.amazon.awssdk.core.exception.SdkClientException;
import software.amazon.awssdk.core.sync.RequestBody;
import software.amazon.awssdk.services.s3.S3Client;
import software.amazon.awssdk.services.s3.model.PutObjectRequest;
import software.amazon.awssdk.services.s3.model.S3Exception;

final class Consumer {
  private static final Gson JSON = new Gson();

  public static void main(String[] args) {
    try {
      var input = new InputStreamReader(System.in, StandardCharsets.UTF_8);
      var settings = JSON.fromJson(input, JsonObject.class);

      if (args[0].equals("clean")) {
        var incomplete = settings.deepCopy();
        incomplete.remove("endpoint");
        assertThrows(IllegalArgumentException.class, () -> new Connection(incomplete));
      }

      var connection = new Connection(settings);
      run(connection, args[0]);
    } catch (Exception | AssertionError error) {
      // SDK exception messages can contain request data.
      System.err.println(error.getClass().getSimpleName());
      System.exit(1);
    }
  }

  static void rejected(int status, String code, Executable operation) {
    var error = assertThrows(S3Exception.class, operation);
    assertEquals(status, error.statusCode());
    assertEquals(code, error.awsErrorDetails().errorCode());
    assertNotNull(error.requestId());
  }

  static void lost(Executable operation) {
    var error = assertThrows(SdkClientException.class, operation);

    for (Throwable cause = error; cause != null; cause = cause.getCause()) {
      if (cause instanceof NoHttpResponseException || cause instanceof EOFException
          || cause instanceof SocketException) {
        return;
      }
    }

    fail("Expected connection loss before a final response");
  }

  static void missing(S3Client client, String key) {
    var error = assertThrows(S3Exception.class,
        () -> client.headObject(request -> request.bucket("photos").key(key)));
    assertEquals(404, error.statusCode());
  }

  private static void run(Connection connection, String name) throws Exception {
    if (name.equals("presign") || name.equals("expiry")) {
      presign(connection, name.equals("expiry"));
      return;
    }

    int attempts = switch (name) {
      case "automatic", "exhausted" -> 2;
      case "default" -> 0;
      default -> 1;
    };

    try (var writer = name.equals("framing") ? connection.client(1, true) : connection.client(attempts);
         var reader = connection.client(1)) {
      switch (name) {
        case "clean" -> assertTrue(writer.listBuckets().buckets().isEmpty());
        case "framing" -> framing(connection, writer, reader);
        case "conditions" -> conditions(writer, reader);
        case "multipart" -> Multipart.complete(writer, reader);
        case "lost-parts" -> Multipart.lostParts(writer);
        case "integrity" -> Integrity.check(connection, writer, reader);
        case "retry", "lost-write", "conflict", "automatic", "default", "exhausted" ->
            write(writer, reader, name);
        default -> fail("Unknown application case");
      }
    }
  }

  private static PutObjectRequest create(String bucket, String key, String id) {
    return PutObjectRequest.builder().bucket(bucket).key(key).ifNoneMatch("*")
        .metadata(Map.of("write-id", id)).build();
  }

  private static void write(S3Client writer, S3Client reader, String name) {
    boolean conditional = name.equals("lost-write") || name.equals("conflict");
    String bucket = conditional ? "reports" : "photos";
    String key = conditional ? "42" : "cover.jpg";
    var request = create(bucket, key, "A");
    var body = RequestBody.fromString(conditional ? "writer-A" : "retry");

    switch (name) {
      case "lost-write" -> {
        lost(() -> writer.putObject(request, body));
        rejected(412, "PreconditionFailed", () -> writer.putObject(request, body));
      }
      case "conflict" -> {
        reader.putObject(create(bucket, key, "B"), RequestBody.fromString("writer-B"));
        rejected(412, "PreconditionFailed", () -> writer.putObject(request, body));
      }
      case "exhausted" -> {
        rejected(500, "InternalError", () -> writer.putObject(request, body));
        missing(reader, key);
        return;
      }
      case "retry" -> {
        rejected(503, "SlowDown", () -> writer.putObject(request, body));
        missing(reader, key);
        writer.putObject(request, body);
      }
      default -> writer.putObject(request, body);
    }

    var read = reader.getObjectAsBytes(r -> r.bucket(bucket).key(key));
    String id = read.response().metadata().get("write-id");
    assertEquals(name.equals("conflict") ? "B" : "A", id);
    assertEquals(conditional ? "writer-" + id : "retry", read.asUtf8String());
  }

  private static void framing(Connection connection, S3Client writer, S3Client reader) {
    var request = create("photos", "retry", "A");
    var body = RequestBody.fromString("retry");
    rejected(500, "InternalError", () -> writer.putObject(request, body));
    missing(reader, "retry");
    writer.putObject(request, body);
    assertEquals("retry", reader.getObjectAsBytes(r -> r.bucket("photos").key("retry")).asUtf8String());

    var head = assertThrows(S3Exception.class,
        () -> writer.headObject(r -> r.bucket("photos").key("head")));
    assertEquals(503, head.statusCode());
    assertNotNull(head.requestId());

    try (var immediate = connection.client(1, false)) {
      var large = RequestBody.fromBytes(new byte[5 << 20]);
      rejected(503, "SlowDown", () -> writer.putObject(create("photos", "continue", "A"), large));
      rejected(503, "SlowDown", () -> immediate.putObject(create("photos", "immediate", "A"), large));
    }

    missing(reader, "continue");
    missing(reader, "immediate");
  }

  private static void conditions(S3Client first, S3Client peer) throws Exception {
    var start = new CyclicBarrier(2);

    try (var pool = Executors.newVirtualThreadPerTaskExecutor()) {
      var tasks = List.of(first, peer).stream().map(client -> pool.submit(() -> {
        String id = client == first ? "A" : "B";
        start.await(5, TimeUnit.SECONDS);

        try {
          client.putObject(create("photos", "conditional", id), RequestBody.fromString(id));
          return id;
        } catch (S3Exception error) {
          assertEquals(412, error.statusCode());
          assertEquals("PreconditionFailed", error.awsErrorDetails().errorCode());
          return "";
        }
      })).toList();

      String winner = tasks.get(0).get() + tasks.get(1).get();
      assertEquals(1, winner.length());

      rejected(412, "PreconditionFailed", () -> first.putObject(
          r -> r.bucket("photos").key("conditional").ifMatch("\"stale\""), RequestBody.empty()));

      var read = peer.getObjectAsBytes(r -> r.bucket("photos").key("conditional"));
      assertEquals(winner, read.asUtf8String());
      assertEquals(winner, read.response().metadata().get("write-id"));
      peer.deleteObject(r -> r.bucket("photos").key("conditional"));
      first.putObject(create("photos", "conditional", "new"), RequestBody.fromString("new"));
    }
  }

  private static void presign(Connection connection, boolean shortLived) {
    try (var signer = connection.signer()) {
      var get = signer.presignGetObject(r -> r
          .signatureDuration(Duration.ofSeconds(shortLived ? 2 : 60))
          .getObjectRequest(request -> request.bucket("photos").key("signed")));

      var read = Map.of("url", get.url().toString(), "headers", Map.of());

      if (shortLived) {
        System.out.println(JSON.toJson(read));
        return;
      }

      var put = signer.presignPutObject(r -> r.signatureDuration(Duration.ofMinutes(1))
          .putObjectRequest(request -> request.bucket("photos").key("signed")
              .metadata(Map.of("write-id", "signed"))));

      var headers = Map.of("x-amz-meta-write-id", "signed");
      var write = Map.of("url", put.url().toString(), "headers", headers);
      System.out.println(JSON.toJson(Map.of("get", read, "put", write)));
    }
  }
}
