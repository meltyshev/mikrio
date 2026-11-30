---
description: Let a browser write one text file directly to a private bucket.
---

# Upload a browser file with a presigned URL

Let a browser write one text file directly to a private bucket. Python signs a
PUT for `uploads/note.txt`. The browser receives the URL and sends the file with
the content type covered by the signature.

## Sign the upload

Install the packages and save this as
[`sign_upload.py`](../../examples/browser-upload/sign_upload.py).

```sh
python -m pip install mikrio boto3
```

```python
--8<-- "examples/browser-upload/sign_upload.py"
```

```sh
python sign_upload.py
```

Leave the script running. Copy the URL it prints. Anyone holding it can replace
this one object until the URL expires after five minutes or the listener stops.

## Send the file

In a second terminal, create an empty directory and save only the following file
there as [`upload.html`](../../examples/browser-upload/upload.html). Serve that
directory so the page has the exact origin allowed by the bucket's CORS rule.

```html
--8<-- "examples/browser-upload/upload.html"
```

```sh
python -m http.server 8001 --bind 127.0.0.1
```

Open `http://127.0.0.1:8001/upload.html`, paste the URL, choose a text file, and
click **Upload**. When the page says **Uploaded**, press Enter in the first
terminal. Python prints the number of bytes in the stored object. Stop the page
server with Ctrl+C.

If the browser blocks the request, check the page origin, including its port. If
storage returns 403, check the URL expiry and the signed `Content-Type`. For
user accounts, create-only uploads, and backend verification, see the
[attachment application](../../examples/node/attachments/README.md).
