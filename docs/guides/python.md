---
description: Save a note, exit Python, and read the note in a second process.
---

# Store and read an object in Python

Save a note, exit Python, and read the note in a second process. Both scripts
open the same local directory. Use a fresh working directory and a supported
[CPython installation](../../SUPPORT.md#platforms).

## Write the note

Install mikrio in your Python environment.

```sh
python -m pip install mikrio
```

Save this as [`write_object.py`](../../examples/python/write_object.py). The
store creates the `storage` directory. Inside it, `notes` is a bucket and
`hello.txt` is an object key.

```python
--8<-- "examples/python/write_object.py"
```

## Read it back

Save this as [`read_object.py`](../../examples/python/read_object.py). Opening
with `create_if_missing=False` makes a mistyped directory fail. The 1 KiB bound
suits this short text object.

```python
--8<-- "examples/python/read_object.py"
```

Run both scripts from the same directory.

```sh
python write_object.py
python read_object.py
```

The reader prints `Hello from mikrio!`. Run the reader again to check that the
note survived both processes. For an object of unknown size, use a
[streaming read](stream-file.md).
