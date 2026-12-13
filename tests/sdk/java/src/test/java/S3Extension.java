import com.google.gson.Gson;
import com.google.gson.JsonObject;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.extension.AfterEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.ParameterContext;
import org.junit.jupiter.api.extension.ParameterResolver;

public final class S3Extension implements ParameterResolver, AfterEachCallback {
  private static final ExtensionContext.Namespace SPACE =
      ExtensionContext.Namespace.create(S3Extension.class);

  @Override
  public boolean supportsParameter(ParameterContext parameter, ExtensionContext context) {
    return context.getTestMethod().isPresent() && parameter.getParameter().getType() == Fixture.class;
  }

  @Override
  public Fixture resolveParameter(ParameterContext parameter, ExtensionContext context) {
    var store = context.getStore(SPACE);
    var existing = store.get(Fixture.class, Fixture.class);

    if (existing != null) {
      return existing;
    }

    try {
      var fixture = new Fixture();
      store.put(Fixture.class, fixture);
      fixture.open();
      return fixture;
    } catch (IOException error) {
      throw new IllegalStateException("Fixture setup failed", error);
    }
  }

  @Override
  public void afterEach(ExtensionContext context) throws IOException {
    var fixture = context.getStore(SPACE).remove(Fixture.class, Fixture.class);

    if (fixture != null) {
      fixture.close();
    }
  }

  static final class Fixture implements AutoCloseable {
    private final Process child;
    private final BufferedWriter input;
    private final BufferedReader output;
    private final Gson json = new Gson();
    private int sequence;
    private Connection connection;

    Fixture() throws IOException {
      child = new ProcessBuilder(System.getenv("MIKRIO_CLI_TEST_BINARY"), "test", "stdio")
          .redirectError(ProcessBuilder.Redirect.DISCARD).start();
      input = child.outputWriter(StandardCharsets.UTF_8);
      output = child.inputReader(StandardCharsets.UTF_8);
    }

    private JsonObject command(String op, Map<String, ?> args) throws IOException {
      var request = Map.of("schemaVersion", 1, "id", ++sequence, "op", op, "args", args);
      input.write(json.toJson(request));
      input.write('\n');
      input.flush();
      var reply = json.fromJson(output.readLine(), JsonObject.class);

      if (reply == null || reply.get("schemaVersion").getAsInt() != 1
          || reply.get("id").getAsInt() != sequence || reply.has("error")) {
        throw new IOException("Fixture command failed");
      }

      return reply.getAsJsonObject("result");
    }

    private void open() throws IOException {
      var scenario = Map.of("schemaVersion", 1, "buckets", List.of("photos"));
      connection = new Connection(command("open", Map.of("scenario", scenario)));
    }

    Connection connection() {
      return connection;
    }

    int attempts() throws IOException {
      return command("events", Map.of("operation", "PutObject")).getAsJsonArray("items").size();
    }

    @Override
    public void close() throws IOException {
      try (input; output) {
        if (connection != null && !command("close", Map.of()).get("closed").getAsBoolean()) {
          throw new IOException("Unconfirmed fixture close");
        }
      } finally {
        try {
          if (!child.waitFor(10, TimeUnit.SECONDS)) {
            child.destroyForcibly().waitFor();
            throw new IOException("Fixture process did not exit");
          }

          if (child.exitValue() != 0) {
            throw new IOException("Fixture verification or cleanup failed");
          }
        } catch (InterruptedException error) {
          Thread.currentThread().interrupt();
          throw new IOException("Interrupted during fixture shutdown", error);
        }
      }
    }
  }
}
