using Amazon.S3;
using Amazon.S3.Model;
using Amazon.S3.Transfer;
using Xunit;

namespace Mikrio.Tests;

internal static class Integrity
{
  private const string Bucket = "photos";

  public static async Task Check(AmazonS3Client writer, AmazonS3Client reader)
  {
    const string key = "objects/a";

    var put = await writer.PutObjectAsync(new PutObjectRequest
    {
      BucketName = Bucket,
      Key = key,
      ChecksumAlgorithm = ChecksumAlgorithm.CRC32,
      ContentBody = "abcdef"
    });

    Assert.Equal("S4457w==", put.ChecksumCRC32);

    await Consumer.Rejected(400, "BadDigest", () => writer.PutObjectAsync(new PutObjectRequest
    {
      BucketName = Bucket,
      Key = key,
      ChecksumCRC32 = "AAAAAA==",
      ContentBody = "changed"
    }));

    Assert.Equal("abcdef"u8.ToArray(), await Consumer.Read(await reader.GetObjectAsync(Bucket, key)));

    var partial = await reader.GetObjectAsync(new GetObjectRequest
    {
      BucketName = Bucket,
      Key = key,
      ByteRange = new ByteRange(1, 3)
    });

    Assert.Equal("bcd"u8.ToArray(), await Consumer.Read(partial));
    await writer.PutObjectAsync(new PutObjectRequest { BucketName = Bucket, Key = "objects/b", ContentBody = "" });

    const string copy = "objects/c/leaf";
    await writer.CopyObjectAsync(Bucket, key, Bucket, copy);

    await writer.PutObjectTaggingAsync(new PutObjectTaggingRequest
    {
      BucketName = Bucket,
      Key = copy,
      Tagging = new Tagging { TagSet = [new Tag { Key = "kind", Value = "copy" }] }
    });

    var tags = await reader.GetObjectTaggingAsync(new GetObjectTaggingRequest { BucketName = Bucket, Key = copy });
    var tag = Assert.Single(tags.Tagging);
    Assert.Equal("kind", tag.Key);
    Assert.Equal("copy", tag.Value);

    var pages = reader.Paginators.ListObjectsV2(new ListObjectsV2Request
    {
      BucketName = Bucket,
      Prefix = "objects/",
      Delimiter = "/",
      MaxKeys = 1
    });

    var keys = new List<string>();

    await foreach (var page in pages.Responses)
    {
      keys.AddRange((page.S3Objects ?? []).Select(item => item.Key));
      keys.AddRange(page.CommonPrefixes ?? []);
      Assert.True(keys.Count <= 3);
    }

    Assert.Equal([key, "objects/b", "objects/c/"], keys);

    var batch = new DeleteObjectsRequest
    {
      BucketName = Bucket,
      Objects = [new KeyVersion { Key = key, ETag = "\"stale\"" }, new KeyVersion { Key = "objects/b" }]
    };

    var error = await Assert.ThrowsAsync<DeleteObjectsException>(() => writer.DeleteObjectsAsync(batch));
    var deleted = error.Response;
    Assert.Equal("PreconditionFailed", Assert.Single(deleted.DeleteErrors).Code);
    Assert.Equal("objects/b", Assert.Single(deleted.DeletedObjects).Key);
    await Transfer(writer, reader, CancellationToken.None);
  }

  public static async Task Transfer(AmazonS3Client writer, AmazonS3Client reader, CancellationToken cancellation)
  {
    var bytes = new byte[(10 << 20) + 1];
    new Random(42).NextBytes(bytes);
    using var stream = new UnevenStream(bytes);
    using var transfers = new TransferUtility(writer, new TransferUtilityConfig { MinSizeBeforePartUpload = 5 << 20 });

    await transfers.UploadAsync(new TransferUtilityUploadRequest
    {
      BucketName = Bucket,
      Key = "transfer",
      InputStream = stream,
      PartSize = 5 << 20
    }, cancellation);

    Assert.Equal(bytes, await Consumer.Read(await reader.GetObjectAsync(Bucket, "transfer", cancellation)));
    var path = Path.GetTempFileName();

    try
    {
      await transfers.DownloadAsync(path, Bucket, "transfer", cancellation);
      Assert.Equal(bytes, await File.ReadAllBytesAsync(path, cancellation));
    }
    finally
    {
      File.Delete(path);
    }
  }

  private sealed class UnevenStream(byte[] bytes) : MemoryStream(bytes)
  {
    public override int Read(byte[] buffer, int offset, int count) =>
      base.Read(buffer, offset, Math.Min(count, 8191));

    public override ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellation = default) =>
      base.ReadAsync(buffer[..Math.Min(buffer.Length, 8191)], cancellation);
  }
}
