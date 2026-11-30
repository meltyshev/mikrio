import { Store } from "@mikrio/node";

await using store = await Store.open({ directory: "./storage" });
await store.createBucket({ bucket: "notes" });

await store.putObject({
  bucket: "notes",
  key: "hello.txt",
  body: Buffer.from("Hello from mikrio!"),
  contentType: "text/plain",
});

const result = await store.getObject({ bucket: "notes", key: "hello.txt" });
await using body = result.body;
const message = await body.readAll({ maxBytes: 1024 });

console.log(new TextDecoder().decode(message));
