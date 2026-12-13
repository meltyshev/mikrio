import com.google.gson.JsonObject;
import java.net.URI;
import java.time.Duration;
import software.amazon.awssdk.auth.credentials.AwsBasicCredentials;
import software.amazon.awssdk.auth.credentials.StaticCredentialsProvider;
import software.amazon.awssdk.core.client.config.ClientOverrideConfiguration;
import software.amazon.awssdk.core.interceptor.Context;
import software.amazon.awssdk.core.interceptor.ExecutionAttributes;
import software.amazon.awssdk.core.interceptor.ExecutionInterceptor;
import software.amazon.awssdk.http.apache5.Apache5HttpClient;
import software.amazon.awssdk.http.apache5.ProxyConfiguration;
import software.amazon.awssdk.http.nio.netty.NettyNioAsyncHttpClient;
import software.amazon.awssdk.regions.Region;
import software.amazon.awssdk.retries.StandardRetryStrategy;
import software.amazon.awssdk.services.s3.S3AsyncClient;
import software.amazon.awssdk.services.s3.S3Client;
import software.amazon.awssdk.services.s3.S3Configuration;
import software.amazon.awssdk.services.s3.presigner.S3Presigner;

final class Connection implements ExecutionInterceptor {
  private final URI endpoint;
  private final StaticCredentialsProvider credentials;

  Connection(JsonObject settings) {
    if (!settings.has("endpoint")) {
      throw new IllegalArgumentException("Missing fixture endpoint");
    }

    endpoint = URI.create(settings.get("endpoint").getAsString());
    int port = endpoint.getPort();

    if (port < 1 || port > 65535 || !endpoint.toString().equals("http://127.0.0.1:" + port)
        || !"us-east-1".equals(settings.get("region").getAsString())
        || !settings.get("pathStyle").getAsBoolean()) {
      throw new IllegalArgumentException("Invalid fixture origin");
    }

    var keys = settings.getAsJsonObject("credentials");
    credentials = StaticCredentialsProvider.create(AwsBasicCredentials.create(
        keys.get("accessKeyId").getAsString(), keys.get("secretAccessKey").getAsString()));
  }

  @Override
  public void beforeTransmission(Context.BeforeTransmission context, ExecutionAttributes attributes) {
    var uri = context.httpRequest().getUri();

    if (!uri.getScheme().equals(endpoint.getScheme())
        || !uri.getRawAuthority().equals(endpoint.getRawAuthority())) {
      throw new IllegalArgumentException("Unexpected SDK origin");
    }
  }

  private ClientOverrideConfiguration options(int attempts) {
    var builder = ClientOverrideConfiguration.builder()
        .apiCallTimeout(Duration.ofSeconds(30))
        .addExecutionInterceptor(this);

    if (attempts != 0) {
      builder.retryStrategy(StandardRetryStrategy.builder().maxAttempts(attempts).build());
    }

    return builder.build();
  }

  S3Client client(int attempts) {
    return client(attempts, null);
  }

  S3Client client(int attempts, Boolean expectContinue) {
    var proxy = ProxyConfiguration.builder()
        .useSystemPropertyValues(false).useEnvironmentVariableValues(false).build();

    var http = Apache5HttpClient.builder().proxyConfiguration(proxy);

    if (expectContinue != null) {
      http.expectContinueEnabled(expectContinue);
    }

    return S3Client.builder()
        .endpointOverride(endpoint)
        .region(Region.US_EAST_1)
        .credentialsProvider(credentials)
        .forcePathStyle(true)
        .httpClientBuilder(http)
        .overrideConfiguration(options(attempts))
        .build();
  }

  S3AsyncClient asyncClient() {
    var proxy = software.amazon.awssdk.http.nio.netty.ProxyConfiguration.builder()
        .useSystemPropertyValues(false).useEnvironmentVariableValues(false).build();

    return S3AsyncClient.builder()
        .endpointOverride(endpoint)
        .region(Region.US_EAST_1)
        .credentialsProvider(credentials)
        .forcePathStyle(true)
        .httpClientBuilder(NettyNioAsyncHttpClient.builder().proxyConfiguration(proxy))
        .overrideConfiguration(options(1))
        .multipartEnabled(true)
        .build();
  }

  S3Presigner signer() {
    return S3Presigner.builder()
        .endpointOverride(endpoint)
        .region(Region.US_EAST_1)
        .credentialsProvider(credentials)
        .serviceConfiguration(S3Configuration.builder().pathStyleAccessEnabled(true).build())
        .build();
  }
}
