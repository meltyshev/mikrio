---
description: Keep the first report when two writers choose the same key.
---

# Write an object only if its key is free

Keep the first report when two writers choose the same key. Pass
`if_none_match="*"` on the write. The store checks the condition as it commits,
so there is no gap between checking the key and writing the object.

## Try two writes

Install `mikrio` with `python -m pip install mikrio`. Save this as
[`create_once.py`](../../examples/python/create_once.py).

```python
--8<-- "examples/python/create_once.py"
```

```sh
python create_once.py
```

Expected output:

```text
daily.txt already exists
first report
```

Handle `PreconditionFailed` when an existing key is an expected outcome. Other
errors propagate to the caller. To replace a known revision, pass its ETag as
`if_match`. See
[conditional object operations](../compatibility.md#object-behavior).
