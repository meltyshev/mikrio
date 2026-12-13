using System.Diagnostics;
using System.Text.Json;
using Xunit;

namespace Mikrio.Tests;

public sealed class UploadTests : IAsyncLifetime
{
  private readonly Process child = new();
  private int sequence;
  private Connection? connection;

  public async ValueTask InitializeAsync()
  {
    child.StartInfo = new ProcessStartInfo
    {
      FileName = Environment.GetEnvironmentVariable("MIKRIO_CLI_TEST_BINARY")
        ?? throw new InvalidOperationException("Missing mikrio executable"),
      ArgumentList = { "test", "stdio" },
      RedirectStandardInput = true,
      RedirectStandardOutput = true,
      RedirectStandardError = true,
      UseShellExecute = false
    };

    child.Start();
    child.BeginErrorReadLine();

    try
    {
      var scenario = new { schemaVersion = 1, buckets = new[] { "photos" } };
      connection = new Connection(await Command("open", new { scenario }));
    }
    catch
    {
      await DisposeAsync();
      throw;
    }
  }

  private async Task<JsonElement> Command(string op, object args)
  {
    var request = new { schemaVersion = 1, id = ++sequence, op, args };
    await child.StandardInput.WriteLineAsync(JsonSerializer.Serialize(request));
    var line = await child.StandardOutput.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(60));
    using var reply = JsonDocument.Parse(line ?? throw new EndOfStreamException());
    var root = reply.RootElement;
    Assert.Equal(1, root.GetProperty("schemaVersion").GetInt32());
    Assert.Equal(sequence, root.GetProperty("id").GetInt32());
    Assert.False(root.TryGetProperty("error", out _));
    return root.GetProperty("result").Clone();
  }

  [Fact]
  public async Task TransferUtilityVerifiesMultipartBytes()
  {
    Assert.NotNull(connection);
    using var writer = connection.Client();
    using var reader = connection.Client();
    var cancellation = TestContext.Current.CancellationToken;
    await Integrity.Transfer(writer, reader, cancellation);

    await Consumer.Rejected(412, "PreconditionFailed", () =>
      writer.PutObjectAsync(Consumer.Create("photos", "transfer", "B", "changed"), cancellation));

    var page = await Command("events", new { });
    var items = page.GetProperty("items").EnumerateArray().ToArray();
    var parts = items.Where(item => item.GetProperty("operation").GetString() == "UploadPart");
    Assert.Equal([1, 2, 3], parts.Select(item => item.GetProperty("partNumber").GetInt32()).Order());

    var complete = items.Where(item => item.GetProperty("operation").GetString() == "CompleteMultipartUpload").ToArray();
    Assert.Equal("Committed", Assert.Single(complete).GetProperty("outcome").GetString());
    string directory = Environment.GetEnvironmentVariable("MIKRIO_TEST_RESULTS")
      ?? throw new InvalidOperationException("Missing results directory");

    await using var file = File.Open(Path.Combine(directory, "transfer.count"), FileMode.CreateNew);
    await JsonSerializer.SerializeAsync(file, complete.Length, cancellationToken: cancellation);
  }

  public async ValueTask DisposeAsync()
  {
    using (child)
    {
      try
      {
        if (connection != null)
        {
          var result = await Command("close", new { });
          Assert.True(result.GetProperty("closed").GetBoolean());
        }
      }
      finally
      {
        child.StandardInput.Close();

        try
        {
          await child.WaitForExitAsync().WaitAsync(TimeSpan.FromSeconds(10));
        }
        catch (TimeoutException)
        {
          child.Kill();
          await child.WaitForExitAsync();
          throw;
        }

        Assert.Equal(0, child.ExitCode);
      }
    }
  }
}
