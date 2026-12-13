import static org.junit.jupiter.api.Assertions.assertEquals;

import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import org.junit.jupiter.api.RepeatedTest;
import org.junit.jupiter.api.RepetitionInfo;
import org.junit.jupiter.api.extension.ExtendWith;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import software.amazon.awssdk.core.async.AsyncRequestBody;
import software.amazon.awssdk.core.sync.RequestBody;
import software.amazon.awssdk.services.s3.model.PutObjectRequest;

@ExtendWith(S3Extension.class)
final class UploadTest {
  @RepeatedTest(2)
  void synchronous(RepetitionInfo info, S3Extension.Fixture fixture) throws Exception {
    upload(fixture, "sync-" + info.getCurrentRepetition(), false);
  }

  @ParameterizedTest
  @ValueSource(strings = {"first", "second"})
  void asynchronous(String value, S3Extension.Fixture fixture) throws Exception {
    upload(fixture, value, true);
  }

  private void upload(S3Extension.Fixture fixture, String value, boolean async) throws Exception {
    var request = PutObjectRequest.builder().bucket("photos").key("shared").ifNoneMatch("*").build();
    assertEquals(0, fixture.attempts());

    try (var client = fixture.connection().client(1)) {
      if (async) {
        try (var writer = fixture.connection().asyncClient()) {
          writer.putObject(request, AsyncRequestBody.fromString(value)).join();
        }
      } else {
        client.putObject(request, RequestBody.fromString(value));
      }

      Consumer.rejected(412, "PreconditionFailed",
          () -> client.putObject(request, RequestBody.fromString("changed")));

      var stored = client.getObjectAsBytes(r -> r.bucket("photos").key("shared"));
      assertEquals(value, stored.asUtf8String());
      int count = fixture.attempts();
      assertEquals(2, count);
      var path = Path.of(System.getenv("MIKRIO_TEST_RESULTS"), value + ".count");
      Files.writeString(path, Integer.toString(count), StandardOpenOption.CREATE_NEW);
    }
  }
}
