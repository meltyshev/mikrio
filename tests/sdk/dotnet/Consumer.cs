using System.Net;
using System.Text;
using System.Text.Json;
using Amazon.S3;
using Amazon.S3.Model;
using Xunit;
using Xunit.Runner.InProc.SystemConsole;

namespace Mikrio.Tests;

internal static class Consumer
{
  public static async Task<int> Main(string[] args)
  {
    if (args is ["version"])
    {
      Console.WriteLine(Environment.Version);
      return 0;
    }

    if (args is not ["pipe", var scenario])
    {
      return await ConsoleRunner.Run(args);
    }

    try
    {
      using var settings = await JsonDocument.ParseAsync(Console.OpenStandardInput());
      if (scenario == "clean")
      {
        using var incomplete = JsonDocument.Parse("{}");
        Assert.Throws<ArgumentException>(() => new Connection(incomplete.RootElement));
      }

      var connection = new Connection(settings.RootElement, scenario == "framing" ? true : null);

      int? attempts = scenario switch
      {
        "default" => null,
        "exhausted" or "automatic" => 2,
        _ => 1
      };

      using var writer = connection.Client(attempts);
      using var reader = connection.Client();

      if (scenario == "framing")
      {
        using var immediate = new Connection(settings.RootElement, false).Client();
        await Framing(writer, reader, immediate);
      }
      else
      {
        await Run(scenario, writer, reader);
      }

      return 0;
    }
    catch (Exception error)
    {
      Console.Error.WriteLine(error.GetType().Name);
      return 1;
    }
  }

  private static async Task Run(string name, AmazonS3Client writer, AmazonS3Client reader)
  {
    switch (name)
    {
      case "clean":
        Assert.Empty((await writer.ListBucketsAsync()).Buckets ?? []);
        break;
      case "presign":
      case "expiry":
        await Presign(writer, name == "expiry");
        break;
      case "conditions":
        await Conditions(writer, reader);
        break;
      case "multipart":
        await Multipart.Complete(writer, reader);
        break;
      case "lost-parts":
        await Multipart.LostParts(writer);
        break;
      case "integrity":
        await Integrity.Check(writer, reader);
        break;
      case "retry" or "lost-write" or "conflict" or "automatic" or "default" or "exhausted":
        await Write(writer, reader, name);
        break;
      default:
        throw new ArgumentException("Unknown application case");
    }
  }

  internal static async Task Rejected(int status, string code, Func<Task> operation)
  {
    var error = await Assert.ThrowsAsync<AmazonS3Exception>(operation);
    Assert.Equal((HttpStatusCode)status, error.StatusCode);
    Assert.Equal(code, error.ErrorCode);
    Assert.NotEmpty(error.RequestId);
  }

  internal static async Task Lost(Func<Task> operation)
  {
    var transport = await Assert.ThrowsAsync<HttpIOException>(operation);
    Assert.Equal(HttpRequestError.ResponseEnded, transport.HttpRequestError);
  }

  internal static async Task Missing(AmazonS3Client client, string key)
  {
    var error = await Assert.ThrowsAsync<AmazonS3Exception>(() => client.GetObjectMetadataAsync("photos", key));
    Assert.Equal(HttpStatusCode.NotFound, error.StatusCode);
  }

  internal static async Task<byte[]> Read(GetObjectResponse response)
  {
    using (response)
    using (var buffer = new MemoryStream())
    {
      await response.ResponseStream.CopyToAsync(buffer);
      return buffer.ToArray();
    }
  }

  internal static PutObjectRequest Create(string bucket, string key, string id, string body)
  {
    return new PutObjectRequest
    {
      BucketName = bucket,
      Key = key,
      IfNoneMatch = "*",
      Metadata = { ["write-id"] = id },
      ContentBody = body
    };
  }

  private static async Task Write(AmazonS3Client writer, AmazonS3Client reader, string name)
  {
    bool conditional = name is "lost-write" or "conflict";
    string bucket = conditional ? "reports" : "photos";
    string key = conditional ? "42" : "cover.jpg";
    Task Put() => writer.PutObjectAsync(Create(bucket, key, "A", conditional ? "writer-A" : "retry"));

    switch (name)
    {
      case "lost-write":
        await Lost(Put);
        await Rejected(412, "PreconditionFailed", Put);
        break;
      case "conflict":
        await reader.PutObjectAsync(Create(bucket, key, "B", "writer-B"));
        await Rejected(412, "PreconditionFailed", Put);
        break;
      case "exhausted":
        await Rejected(500, "InternalError", Put);
        await Missing(reader, key);
        return;
      case "retry":
        await Rejected(503, "SlowDown", Put);
        await Missing(reader, key);
        await Put();
        break;
      default:
        await Put();
        break;
    }

    var response = await reader.GetObjectAsync(bucket, key);
    var id = response.Metadata["write-id"];
    var bytes = await Read(response);
    Assert.Equal(name == "conflict" ? "B" : "A", id);
    Assert.Equal(conditional ? "writer-" + id : "retry", Encoding.UTF8.GetString(bytes));
  }

  private static async Task Framing(AmazonS3Client writer, AmazonS3Client reader, AmazonS3Client immediate)
  {
    Task Put() => writer.PutObjectAsync(Create("photos", "retry", "A", "retry"));
    await Rejected(500, "InternalError", Put);
    await Missing(reader, "retry");
    await Put();
    Assert.Equal("retry"u8.ToArray(), await Read(await reader.GetObjectAsync("photos", "retry")));

    var head = await Assert.ThrowsAsync<AmazonS3Exception>(() => writer.GetObjectMetadataAsync("photos", "head"));
    Assert.Equal(HttpStatusCode.ServiceUnavailable, head.StatusCode);
    Assert.NotEmpty(head.RequestId);

    var payload = new string('x', 5 << 20);
    await Rejected(503, "SlowDown", () => writer.PutObjectAsync(Create("photos", "continue", "A", payload)));
    await Rejected(503, "SlowDown", () => immediate.PutObjectAsync(Create("photos", "immediate", "A", payload)));

    await Missing(reader, "continue");
    await Missing(reader, "immediate");
  }

  private static async Task Conditions(AmazonS3Client writer, AmazonS3Client reader)
  {
    var start = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);

    async Task<string> Race(AmazonS3Client client, string id)
    {
      await start.Task;

      try
      {
        await client.PutObjectAsync(Create("photos", "conditional", id, id));
        return id;
      }
      catch (AmazonS3Exception error) when (error.StatusCode == HttpStatusCode.PreconditionFailed)
      {
        Assert.Equal("PreconditionFailed", error.ErrorCode);
        return "";
      }
    }

    var results = Task.WhenAll(Race(writer, "A"), Race(reader, "B"));
    start.SetResult();
    string winner = Assert.Single(await results, id => id.Length != 0);

    await Rejected(412, "PreconditionFailed", () => reader.PutObjectAsync(new PutObjectRequest
    {
      BucketName = "photos",
      Key = "conditional",
      IfMatch = "\"stale\"",
      ContentBody = "changed"
    }));

    var response = await reader.GetObjectAsync("photos", "conditional");
    var writeId = response.Metadata["write-id"];
    Assert.Equal(winner, Encoding.UTF8.GetString(await Read(response)));
    Assert.Equal(winner, writeId);
    await writer.DeleteObjectAsync("photos", "conditional");
    await writer.PutObjectAsync(Create("photos", "conditional", "new", "new"));
  }

  private static async Task Presign(AmazonS3Client writer, bool shortLived)
  {
    var request = new GetPreSignedUrlRequest
    {
      BucketName = "photos",
      Key = "signed",
      Protocol = Protocol.HTTP,
      Verb = HttpVerb.GET,
      Expires = DateTime.UtcNow.AddSeconds(shortLived ? 2 : 60)
    };

    var get = new { url = await writer.GetPreSignedURLAsync(request), headers = new { } };

    if (shortLived)
    {
      Console.WriteLine(JsonSerializer.Serialize(get));
      return;
    }

    request.Verb = HttpVerb.PUT;
    request.Metadata["write-id"] = "signed";
    var headers = new Dictionary<string, string> { ["x-amz-meta-write-id"] = "signed" };
    var put = new { url = await writer.GetPreSignedURLAsync(request), headers };
    Console.WriteLine(JsonSerializer.Serialize(new { get, put }));
  }
}
