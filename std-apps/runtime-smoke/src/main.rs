use std::alloc::{GlobalAlloc, Layout, System};
#[repr(C)]
#[derive(Default, Debug)]
struct Stats {
    mapped: usize,
    live: usize,
    maps: usize,
    unmaps: usize,
}
unsafe extern "C" {
    fn malloc(n: usize) -> *mut u8;
    fn calloc(n: usize, size: usize) -> *mut u8;
    fn realloc(p: *mut u8, n: usize) -> *mut u8;
    fn free(p: *mut u8);
    fn felix_rt_heap_stats(s: *mut Stats);
    fn __errno() -> *mut i32;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn setenv(key: *const u8, value: *const u8, overwrite: i32) -> i32;
    fn getenv(key: *const u8) -> *const i8;
    fn pthread_create(
        out: *mut u32,
        attr: *const u8,
        entry: unsafe extern "C" fn(*mut u8) -> *mut u8,
        arg: *mut u8,
    ) -> i32;
    fn pthread_join(tid: u32, value: *mut *mut u8) -> i32;
}
fn stats() -> Stats {
    let mut s = Stats::default();
    unsafe { felix_rt_heap_stats(&mut s) };
    s
}
static C_THREAD_DTORS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
struct TlsGuard;
impl Drop for TlsGuard {
    fn drop(&mut self) {
        C_THREAD_DTORS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
std::thread_local! { static C_THREAD_TLS: TlsGuard = const { TlsGuard }; }
unsafe extern "C" fn c_thread_entry(arg: *mut u8) -> *mut u8 {
    C_THREAD_TLS.with(|_| ());
    let _ = std::thread::current().id();
    unsafe {
        *__errno() = 700 + arg as i32;
    }
    for _ in 0..30 {
        std::thread::yield_now();
    }
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(700 + arg as i32)
    );
    arg
}
fn mixed_runtime() {
    unsafe {
        assert_eq!(open(c"/missing-c-rust-errno".as_ptr().cast(), 0), -1);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(2));
        let error = std::fs::read("/missing-rust-c-errno").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(2));
        assert_eq!(
            setenv(
                c"POPUG_OS_SHARED_ENV".as_ptr().cast(),
                c"from-c".as_ptr().cast(),
                1
            ),
            0
        );
        assert_eq!(std::env::var("POPUG_OS_SHARED_ENV").unwrap(), "from-c");
        std::env::set_var("POPUG_OS_SHARED_ENV", "from-rust");
        assert_eq!(
            std::ffi::CStr::from_ptr(getenv(c"POPUG_OS_SHARED_ENV".as_ptr().cast())).to_bytes(),
            b"from-rust"
        );
        std::env::remove_var("POPUG_OS_SHARED_ENV");
        assert!(getenv(c"POPUG_OS_SHARED_ENV".as_ptr().cast()).is_null());
        let mut tids = [0u32; 4];
        *__errno() = 555;
        for (i, t) in tids.iter_mut().enumerate() {
            assert_eq!(
                pthread_create(t, std::ptr::null(), c_thread_entry, (i + 1) as *mut u8),
                0
            );
        }
        for (i, t) in tids.into_iter().enumerate() {
            let mut value = std::ptr::null_mut();
            assert_eq!(pthread_join(t, &mut value), 0);
            assert_eq!(value as usize, i + 1);
        }
        assert_eq!(*__errno(), 555);
        assert_eq!(C_THREAD_DTORS.load(std::sync::atomic::Ordering::SeqCst), 4);
    }
    println!("RUNTIME_SHARED_TLS_ERRNO_ENV_PASS");
}
// Exercise ownership transfer before sharing the kernel file offset with C.
fn mixed_file_io() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
        fn fdopen(fd: i32, mode: *const i8) -> *mut std::ffi::c_void;
        fn fwrite(ptr: *const u8, size: usize, n: usize, file: *mut std::ffi::c_void) -> usize;
        fn fflush(file: *mut std::ffi::c_void) -> i32;
        fn fclose(file: *mut std::ffi::c_void) -> i32;
    }
    let path = "/tmp/popug-runtime-mixed-io";
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let raw = file.into_raw_fd();
    let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
    file.write_all(b"Rust:").unwrap();
    unsafe {
        let c_fd = dup(file.as_raw_fd());
        assert!(c_fd >= 0);
        let stream = fdopen(c_fd, c"r+".as_ptr());
        assert!(!stream.is_null());
        assert_eq!(fwrite(b"Newlib".as_ptr(), 1, 6, stream), 6);
        assert_eq!(fflush(stream), 0);
        assert_eq!(file.stream_position().unwrap(), 11);
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "Rust:Newlib");
        assert_eq!(fclose(stream), 0);
    }
    assert_eq!(std::fs::read(path).unwrap(), b"Rust:Newlib");
    std::fs::remove_file(path).unwrap();
    println!("RUNTIME_SHARED_FILE_IO_PASS");
}

fn std_tcp(port: u16) {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::new(10, 0, 2, 2), port)).unwrap();
    // Larger than an Ethernet frame; validate binary data, not just a short line.
    let payload: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
    stream.write_all(&payload).unwrap();
    let mut reply = vec![0; payload.len()];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(reply, payload);
    stream.shutdown(Shutdown::Write).unwrap();
    let mut byte = [0];
    assert_eq!(stream.read(&mut byte).unwrap(), 0);

    let mut read_closed =
        TcpStream::connect((std::net::Ipv4Addr::new(10, 0, 2, 2), port)).unwrap();
    read_closed.shutdown(Shutdown::Read).unwrap();
    assert_eq!(read_closed.read(&mut byte).unwrap(), 0);
    read_closed.shutdown(Shutdown::Write).unwrap();
    println!("RUNTIME_STD_TCP_PASS");
}

fn main() {
    println!("runtime-smoke: start");
    unsafe {
        let base = stats();
        let layout = Layout::from_size_align(128, 64).unwrap();
        let p = System.alloc(layout);
        assert!(!p.is_null());
        p.write_bytes(0x5a, 128);
        assert_eq!(stats().live, base.live + 1);
        free(p); // C frees an allocation from Rust System.
        assert_eq!(stats().live, base.live);
        let p = malloc(128);
        assert!(!p.is_null());
        System.dealloc(p, Layout::from_size_align(128, 16).unwrap());
        assert_eq!(stats().live, base.live);
        let mut ptrs = [std::ptr::null_mut(); 4096];
        for p in &mut ptrs {
            *p = malloc(16);
            assert!(!p.is_null());
            (*p).write_bytes(0xa5, 16);
        }
        let peak = stats();
        assert_eq!(peak.live, base.live + 4096);
        assert!(peak.mapped - base.mapped < 512 * 1024, "{peak:?}");
        for p in ptrs {
            for i in 0..16 {
                assert_eq!(*p.add(i), 0xa5);
            }
            free(p);
        }
        let p = calloc(257, 3);
        assert!(!p.is_null());
        for i in 0..771 {
            assert_eq!(*p.add(i), 0);
        }
        p.write_bytes(0x39, 771);
        let p = realloc(p, 100000);
        assert!(!p.is_null());
        for i in 0..771 {
            assert_eq!(*p.add(i), 0x39);
        }
        let p = realloc(p, 7);
        assert!(!p.is_null());
        free(p);
        // Make the returned pointer observable: LLVM may otherwise elide
        // an allocation whose only use is a null check.
        assert!(std::hint::black_box(calloc(usize::MAX, 2)).is_null());
        let p = malloc(64);
        assert!(!p.is_null());
        p.write_bytes(0x7b, 64);
        assert!(std::hint::black_box(realloc(p, 128 * 1024 * 1024)).is_null());
        for i in 0..64 {
            assert_eq!(*p.add(i), 0x7b);
        }
        free(p);
        for align in [16, 64, 4096, 65536] {
            let l = Layout::from_size_align(1777, align).unwrap();
            let p = System.alloc_zeroed(l);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0);
            for i in 0..1777 {
                assert_eq!(*p.add(i), 0);
            }
            System.dealloc(p, l);
        }
        assert_eq!(stats().live, base.live);
        assert_eq!(stats().mapped, base.mapped);
    }
    println!("runtime-smoke: allocation and reclaim passed");
    let threads: Vec<_> = (0..4)
        .map(|id| {
            std::thread::spawn(move || {
                for round in 0..300 {
                    let v: Vec<Vec<u8>> = (0..32)
                        .map(|n| vec![(id + round) as u8; n * 19 + 1])
                        .collect();
                    for a in &v {
                        assert!(a.iter().all(|x| *x == (id + round) as u8));
                    }
                }
                unsafe {
                    let p = malloc(512);
                    assert!(!p.is_null());
                    p.write_bytes(id as u8, 512);
                    (p as usize, id)
                }
            })
        })
        .collect();
    for t in threads {
        let (p, id) = t.join().unwrap();
        unsafe {
            let p = p as *mut u8;
            for i in 0..512 {
                assert_eq!(*p.add(i), id as u8);
            }
            free(p);
        }
    }
    mixed_runtime();
    mixed_file_io();
    if let Some(port) = std::env::args().nth(1) {
        std_tcp(port.parse().unwrap());
    }
    println!("RUNTIME_SHARED_HEAP_PASS");
}
