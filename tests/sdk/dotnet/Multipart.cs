using System.Buffers.Binary;
using System.IO.Hashing;
using Amazon.S3;
using Amazon.S3.Model;
using Xunit;

namespace Mikrio.Tests;

internal static class Multipart
{
  private const string Bucket = "photos";
  private const string Key = "video.mp4";

  private static async Task<string> Start(AmazonS3Client client)
  {
    var upload = await client.InitiateMultipartUploadAsync(new InitiateMultipartUploadRequest
    {
      BucketName = Bucket,
      Key = Key,
      ChecksumAlgorithm = ChecksumAlgorithm.CRC32,
      ChecksumType = ChecksumType.COMPOSITE
    });

    return upload.UploadId;
  }

  private static async Task<PartETag> Upload(AmazonS3Client client, string id, int number, byte[] bytes)
  {
    using var body = new MemoryStream(bytes);

    var part = await client.UploadPartAsync(new UploadPartRequest
    {
      BucketName = Bucket,
      Key = Key,
      UploadId = id,
      PartNumber = number,
      PartSize = bytes.Length,
      InputStream = body,
      ChecksumAlgorithm = ChecksumAlgorithm.CRC32
    });

    var crc = new byte[4];
    BinaryPrimitives.WriteUInt32BigEndian(crc, Crc32.HashToUInt32(bytes));
    Assert.Equal(Convert.ToBase64String(crc), part.ChecksumCRC32);
    return new PartETag(number, part.ETag) { ChecksumCRC32 = part.ChecksumCRC32 };
  }

  public static async Task Complete(AmazonS3Client client, AmazonS3Client reader)
  {
    string id = await Start(client);
    const int size = 5 << 20;
    var body = new byte[2 * size + 1];
    Array.Fill(body, (byte)1, 0, size);
    Array.Fill(body, (byte)2, size, size);
    body[^1] = 3;

    var parts = await Task.WhenAll(
      Upload(client, id, 1, body[..size]),
      Upload(client, id, 2, body[size..^1]));

    for (int attempt = 0; attempt < 2; attempt++)
    {
      await Consumer.Rejected(503, "SlowDown", () => Upload(client, id, 3, [3]));
    }

    var third = await Upload(client, id, 3, [3]);

    Task Finish() => client.CompleteMultipartUploadAsync(new CompleteMultipartUploadRequest
    {
      BucketName = Bucket,
      Key = Key,
      UploadId = id,
      PartETags = [.. parts, third]
    });

    await Consumer.Lost(Finish);
    Assert.Equal(body, await Consumer.Read(await reader.GetObjectAsync(Bucket, Key)));
    Assert.Empty((await reader.ListMultipartUploadsAsync(Bucket)).MultipartUploads ?? []);
    await Consumer.Rejected(404, "NoSuchUpload", Finish);
    Assert.Equal(body, await Consumer.Read(await reader.GetObjectAsync(Bucket, Key)));
  }

  public static async Task LostParts(AmazonS3Client client)
  {
    await Consumer.Lost(() => Start(client));
    var pending = Assert.Single((await client.ListMultipartUploadsAsync(Bucket)).MultipartUploads);
    Assert.Equal(Key, pending.Key);
    await client.AbortMultipartUploadAsync(Bucket, Key, pending.UploadId);
    Assert.Empty((await client.ListMultipartUploadsAsync(Bucket)).MultipartUploads ?? []);

    var id = await Start(client);
    await Consumer.Lost(() => Upload(client, id, 1, [1]));
    var original = Assert.Single((await client.ListPartsAsync(Bucket, Key, id)).Parts);
    Assert.Equal(1, original.Size);
    await Consumer.Missing(client, Key);

    var replacement = await Upload(client, id, 1, [2, 3]);
    var stored = Assert.Single((await client.ListPartsAsync(Bucket, Key, id)).Parts);
    Assert.Equal(2, stored.Size);
    Assert.Equal(replacement.ETag, stored.ETag);
    await Consumer.Missing(client, Key);
    await client.AbortMultipartUploadAsync(Bucket, Key, id);
    Assert.Empty((await client.ListMultipartUploadsAsync(Bucket)).MultipartUploads ?? []);
  }
}
