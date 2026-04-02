use clap::Parser;
use dashmap::DashMap;
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, Generation, INodeNo, MountOption,
    ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, Request, SessionACL,
};
use log::{debug, info, warn};
use pravaha::{File as PravahaFile, FileSystem as PravahaFs, HttpFileSystem, OpenMode};
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

#[derive(Parser)]
#[command(
    name = env!("CARGO_PKG_NAME"),
    about = env!("CARGO_PKG_DESCRIPTION"),
    version = env!("CARGO_PKG_VERSION"),
)]
struct Cli {
    /// URL to expose (e.g. https://example.com/movie.mkv)
    url: String,

    /// Directory to mount into (must exist and be empty)
    mountpoint: String,

    /// Chunk size for HTTP range requests (bytes)
    #[arg(long, default_value = "262144")]
    chunk_size: u64,

    /// Number of chunks to prefetch ahead during sequential reads
    #[arg(long, default_value = "3")]
    read_ahead_chunks: usize,

    /// Max parallel in-flight HTTP fetches
    #[arg(long, default_value = "8")]
    max_parallel_fetches: usize,

    /// Max LRU cache entries
    #[arg(long, default_value = "64")]
    cache_max_entries: usize,

    /// Max LRU cache size (bytes)
    #[arg(long, default_value = "67108864")]
    cache_max_bytes: usize,

    /// Max retry attempts on network failure
    #[arg(long, default_value = "5")]
    retry_attempts: usize,

    /// Base retry delay (ms)
    #[arg(long, default_value = "200")]
    retry_base_delay: u64,

    /// Max retry delay (ms)
    #[arg(long, default_value = "2000")]
    retry_max_delay: u64,

    /// TCP connect timeout (ms)
    #[arg(long, default_value = "10000")]
    connect_timeout: u64,

    /// HTTP read timeout (ms)
    #[arg(long, default_value = "30000")]
    read_timeout: u64,

    /// Idle connection timeout (ms)
    #[arg(long, default_value = "30000")]
    idle_timeout: u64,
}

const ROOT_INO: u64 = 1;
const FILE_INO: u64 = 2;
const TTL: Duration = Duration::from_secs(1);

fn enoent() -> Errno {
    Errno::from_i32(libc::ENOENT)
}
fn eio() -> Errno {
    Errno::from_i32(libc::EIO)
}
fn ebadf() -> Errno {
    Errno::from_i32(libc::EBADF)
}

struct HttpFs {
    filename: String,
    file_size: u64,
    block_size: u32,
    pravaha_fs: Arc<HttpFileSystem>,
    url: String,
    // DashMap shards the lock open/read/release on different handles
    // never block each other. Value is Arc<dyn File + Send + Sync>:
    handles: DashMap<u64, Arc<dyn PravahaFile + Send + Sync>>,
    next_fh: Mutex<u64>,
}

impl HttpFs {
    fn new(url: &str, fs: HttpFileSystem, cli: &Cli) -> anyhow::Result<Self> {
        let filename = url
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("file")
            .to_string();

        info!("Probing file size for '{}'", url);
        let probe = fs.open(url, OpenMode::Read)?;
        let file_size = match probe.size() {
            Some(s) => s,
            None => anyhow::bail!("Server does not provide Content-Length. Cannot mount."),
        };
        info!("Remote file '{}' → {} bytes", filename, file_size);

        Ok(Self {
            filename,
            file_size,
            block_size: cli.chunk_size as u32,
            pravaha_fs: Arc::new(fs),
            url: url.to_string(),
            handles: DashMap::new(),
            next_fh: Mutex::new(1),
        })
    }

    fn root_attr(&self) -> FileAttr {
        FileAttr {
            ino: INodeNo(ROOT_INO),
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 512,
            flags: 0,
        }
    }

    fn file_attr(&self) -> FileAttr {
        FileAttr {
            ino: INodeNo(FILE_INO),
            size: self.file_size,
            blocks: (self.file_size + 511) / 512,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0o444,
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: self.block_size,
            flags: 0,
        }
    }
}

impl Filesystem for HttpFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent.0 == ROOT_INO && name.to_str() == Some(&self.filename) {
            reply.entry(&TTL, &self.file_attr(), Generation(0));
        } else {
            reply.error(enoent());
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match ino.0 {
            ROOT_INO => reply.attr(&TTL, &self.root_attr()),
            FILE_INO => reply.attr(&TTL, &self.file_attr()),
            _ => reply.error(enoent()),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: fuser::OpenFlags, reply: ReplyOpen) {
        if ino.0 != FILE_INO {
            reply.error(enoent());
            return;
        }
        match self.pravaha_fs.open(&self.url, OpenMode::Read) {
            Ok(file) => {
                let fh = {
                    let mut next = self.next_fh.lock().unwrap();
                    let fh = *next;
                    *next += 1;
                    fh
                };
                // Wrap in Arc so the read handler can clone it without the map lock held.
                let shared: Arc<dyn PravahaFile + Send + Sync> = Arc::from(file);
                self.handles.insert(fh, shared);
                debug!("open() → fh={}", fh);
                // FOPEN_PARALLEL_DIRECT_WRITES isn't a thing for reads, but
                // keeping direct_io=false lets the kernel page-cache also help.
                reply.opened(FileHandle(fh), fuser::FopenFlags::empty());
            }
            Err(e) => {
                warn!("open() failed: {}", e);
                reply.error(eio());
            }
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        if ino.0 != FILE_INO {
            reply.error(enoent());
            return;
        }

        let shared = {
            match self.handles.get(&fh.0) {
                Some(f) => Arc::clone(&*f),
                None => {
                    reply.error(ebadf());
                    return;
                }
            }
        };

        // Clamp to actual file size so we never return garbage bytes.
        let available = self.file_size.saturating_sub(offset);
        let read_size = (size as u64).min(available) as usize;
        if read_size == 0 {
            reply.data(&[]);
            return;
        }

        let mut buf = vec![0u8; read_size];

        // read_at(&self, ...) — no mutex, no seek, fully concurrent.
        match shared.read_at(offset, &mut buf) {
            Ok(n) => {
                debug!("read(off={}, sz={}) → {} bytes", offset, size, n);
                reply.data(&buf[..n]);
            }
            Err(e) => {
                warn!("read_at(off={}, sz={}) failed: {}", offset, size, e);
                reply.error(eio());
            }
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        reply: fuser::ReplyEmpty,
    ) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: fuser::OpenFlags,
        _lock: Option<fuser::LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        self.handles.remove(&fh.0);
        debug!("release(fh={})", fh.0);
        reply.ok();
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if ino.0 != ROOT_INO {
            reply.error(enoent());
            return;
        }
        let entries: Vec<(INodeNo, FileType, &str)> = vec![
            (INodeNo(ROOT_INO), FileType::Directory, "."),
            (INodeNo(ROOT_INO), FileType::Directory, ".."),
            (INodeNo(FILE_INO), FileType::RegularFile, &self.filename),
        ];
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(ino, (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let cli = Cli::parse();

    let pravaha_fs = HttpFileSystem::builder()
        .chunk_size(cli.chunk_size)
        .read_ahead_chunks(cli.read_ahead_chunks)
        .max_parallel_fetches(cli.max_parallel_fetches)
        .cache_max_entries(cli.cache_max_entries)
        .cache_max_bytes(cli.cache_max_bytes)
        .retry_max_attempts(cli.retry_attempts)
        .retry_base_delay(Duration::from_millis(cli.retry_base_delay))
        .retry_max_delay(Duration::from_millis(cli.retry_max_delay))
        .connect_timeout(Duration::from_millis(cli.connect_timeout))
        .read_timeout(Duration::from_millis(cli.read_timeout))
        .idle_timeout(Duration::from_millis(cli.idle_timeout))
        .build();

    let fs = HttpFs::new(&cli.url, pravaha_fs, &cli)?;

    info!(
        "Mounting '{}' at '{}' (file: '{}')",
        cli.url, cli.mountpoint, fs.filename
    );

    let mut opts = Config::default();
    opts.mount_options = vec![MountOption::RO, MountOption::FSName("httpfs".to_string())];
    opts.acl = SessionACL::Owner;
    opts.n_threads = None; // let fuser use its default thread pool
    opts.clone_fd = false;

    fuser::mount2(fs, &cli.mountpoint, &opts)?;
    Ok(())
}
