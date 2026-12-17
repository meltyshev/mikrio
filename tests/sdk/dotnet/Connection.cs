using System.Net.Sockets;
using System.Text.Json;
using Amazon.Runtime;
using Amazon.S3;

namespace Mikrio.Tests;

internal sealed class Connection : HttpClientFactory
{
  private readonly Uri endpoint;
  private readonly BasicAWSCredentials credentials;
  private readonly bool? expectContinue;

  public Connection(JsonElement settings, bool? expectContinue = null)
  {
    this.expectContinue = expectContinue;

    if (!settings.TryGetProperty("endpoint", out var value))
    {
      throw new ArgumentException("Missing endpoint");
    }

    var origin = value.GetString();
    endpoint = new Uri(origin ?? throw new ArgumentException("Missing endpoint"));

    if (endpoint.Port == 0 || origin != $"http://127.0.0.1:{endpoint.Port}" ||
        settings.GetProperty("region").GetString() != "us-east-1" ||
        !settings.GetProperty("pathStyle").GetBoolean())
    {
      throw new ArgumentException("Invalid fixture settings");
    }

    var keys = settings.GetProperty("credentials");
    credentials = new BasicAWSCredentials(
      keys.GetProperty("accessKeyId").GetString(),
      keys.GetProperty("secretAccessKey").GetString());
  }

  public AmazonS3Client Client(int? attempts = 1)
  {
    var config = new AmazonS3Config
    {
      ServiceURL = endpoint.GetLeftPart(UriPartial.Authority),
      AuthenticationRegion = "us-east-1",
      ForcePathStyle = true,
      HttpClientFactory = this,
      Timeout = TimeSpan.FromSeconds(30)
    };

    if (attempts.HasValue)
    {
      config.RetryMode = RequestRetryMode.Standard;
      config.MaxErrorRetry = attempts.Value - 1;
      // The SDK has an independent budget for lost connections.
      config.MaxStaleConnectionRetries = 0;
    }

    return new AmazonS3Client(credentials, config);
  }

  public override bool UseSDKHttpClientCaching(IClientConfig config) => false;
  public override bool DisposeHttpClientsAfterUse(IClientConfig config) => true;

  public override HttpClient CreateHttpClient(IClientConfig config)
  {
    var handler = new SocketsHttpHandler
    {
      UseProxy = false,
      AllowAutoRedirect = false,
      ConnectCallback = async (context, cancellation) =>
      {
        if (context.DnsEndPoint.Host != endpoint.Host || context.DnsEndPoint.Port != endpoint.Port)
        {
          throw new InvalidOperationException("Unexpected SDK origin");
        }

        // The macOS sandbox can reject a dual-mode socket even for 127.0.0.1.
        var socket = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);

        try
        {
          await socket.ConnectAsync(System.Net.IPAddress.Loopback, endpoint.Port, cancellation);
          return new NetworkStream(socket, ownsSocket: true);
        }
        catch
        {
          socket.Dispose();
          throw;
        }
      }
    };

    return new HttpClient(expectContinue.HasValue ? new UploadFraming(handler, expectContinue.Value) : handler);
  }

  private sealed class UploadFraming(HttpMessageHandler handler, bool expectContinue) : DelegatingHandler(handler)
  {
    protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellation)
    {
      if (request.Method == HttpMethod.Put)
      {
        request.Headers.ExpectContinue = expectContinue;
      }

      return base.SendAsync(request, cancellation);
    }
  }
}
