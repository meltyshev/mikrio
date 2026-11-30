---
description:
  Link a small C program to the released mikrio library, open a directory, and
  print the store's region.
---

# Open a local object store from C

Link a small C program to the released mikrio library, open a directory, and
print the store's region. The archive includes the header, the ABI library, and
the matching SQLite library.

## Prepare the library

Download the C archive for your platform from
[GitHub Releases](https://github.com/meltyshev/mikrio/releases). Verify it
against the release's `SHA256SUMS` and extract it. The following commands assume
a macOS or Linux shell. Set `MIKRIO_C` to the absolute path of the extracted
directory containing `include/` and `lib/`.

## Compile and run

Save this as [`store_info.c`](../../examples/c/store_info.c). The program reads
the borrowed region string while the info handle is live. Closing the store
waits for shutdown. Releasing the handle frees the caller's ownership.

```c
--8<-- "examples/c/store_info.c"
```

```sh
cc -std=c11 -Wall -Wextra -Werror store_info.c \
  -I"$MIKRIO_C/include" -L"$MIKRIO_C/lib" \
  -Wl,-rpath,"$MIKRIO_C/lib" -lmikrio -o store-info
./store-info ./storage
```

A new store prints `Region: us-east-1`. Keep both shared libraries together. The
[C API reference](../api.md#c-embedding) describes ownership for bodies,
listeners, and error results.
