# lazyfs

Mount a remote HTTP file as a local file, without downloading it.

lazyfs uses FUSE and HTTP range requests to expose a remote file at a local path. Only the bytes your program actually reads get fetched. A 10GB file you only read the last 4KB of costs one range request.

```
$ lazyfs https://example.com/large.zip ~/mnt
$ ls ~/mnt
large.zip
$ unzip -l ~/mnt/large.zip   # reads only the zip central directory
```

## How it works

When a program opens the mounted file and reads at some offset, lazyfs fires an HTTP range request for exactly that region. Chunks are cached in an LRU memory cache so repeated reads to the same region skip the network. Sequential access triggers read-ahead automatically.

Nothing about the remote file is stored on disk. The cache lives in memory and disappears when you unmount.

## Requirements

- Linux
- FUSE kernel module loaded (`modprobe fuse`)
- `fuse3` package installed (`fusermount3` in PATH)
- Server must support `Content-Length` and `Range` headers

## Installation

```bash
cargo install lazyfs
```

Or build from source:

```bash
git clone https://github.com/rhythmcache/lazyfs
cd lazyfs
cargo build --release
./target/release/lazyfs --help
```

## Usage

```
lazyfs <URL> <MOUNTPOINT> [OPTIONS]
```

```bash
# basic
lazyfs https://example.com/movie.mkv ~/mnt

# tune cache and chunk size
lazyfs https://example.com/archive.tar.gz ~/mnt \
  --chunk-size 524288 \
  --cache-max-bytes 134217728 \
  --cache-max-entries 128

# enable read-ahead for sequential workloads
lazyfs https://example.com/file.bin ~/mnt \
  --read-ahead \
  --read-ahead-trigger 65536

# adjust timeouts for slow servers
lazyfs https://example.com/file.iso ~/mnt \
  --connect-timeout 15000 \
  --read-timeout 60000
```

Unmount when done:

```bash
fusermount3 -u ~/mnt
```

## Options

| Flag | Default | Description |
|---|---|---|
| `--chunk-size` | 262144 | Bytes per HTTP range request |
| `--read-ahead` | off | Enable sequential read-ahead |
| `--read-ahead-trigger` | 131072 | Bytes read before read-ahead kicks in |
| `--cache-max-entries` | 64 | Max number of cached chunks |
| `--cache-max-bytes` | 67108864 | Max total cache size in bytes |
| `--retry-attempts` | 5 | Retries on network failure |
| `--retry-base-delay` | 200 | Base retry backoff in ms |
| `--retry-max-delay` | 2000 | Max retry backoff in ms |
| `--connect-timeout` | 10000 | TCP connect timeout in ms |
| `--read-timeout` | 30000 | HTTP read timeout in ms |
| `--idle-timeout` | 30000 | Idle connection timeout in ms |

## What it is good for

- Inspecting large archives without downloading them (`unzip -l`, `tar -t`)
- Playing remote video files with `mpv` , only the parts you watch get fetched
- Reading the end of log files or examining file headers
- Anywhere you need random access into a remote file and downloading the whole thing is wasteful

## What it does not do

- No write support
- No directory trees — one URL maps to one file
- No disk cache — everything is in memory, gone on unmount
- Won't work if the server does not support range requests
- Won't mount if the server does not send `Content-Length`

## Built on

lazyfs is powered by [pravaha](https://github.com/rhythmcache/pravaha), an HTTP filesystem library that handles range requests, LRU caching, read-ahead, and retry logic. lazyfs is essentially a FUSE frontend for it , if you want to build something similar or need HTTP range-based file access in your own Rust project, pravaha is the library to look at.

## License

Apache 2.0