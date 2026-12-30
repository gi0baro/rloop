use std::{
    collections::{BinaryHeap, VecDeque},
    io::Read,
    mem,
    os::fd::{AsRawFd, FromRawFd},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{self, AtomicBool},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use mio::{
    Interest, Poll, Token, Waker, event,
    net::{TcpListener, TcpStream},
};
use pyo3::{prelude::*, types::PyBytes};

use crate::{
    handles::{BoxedHandle, CBHandle, CBLTHandle, Handle, TimerHandle, cb_handle_match_args},
    io::{ScheduledIO, Source, TOKEN_SIGNALS, TOKEN_WAKER},
    log::{LogExc, log_exc_to_py_ctx},
    py::{copy_context, weakset},
    server::Server,
    sock::{PseudoSocket, PySockHandleData, PySockOp, PySockOpHandle, SocketWrapper},
    tcp::{TCPReadHandle, TCPServer, TCPServerRef, TCPTransport, TCPWriteHandle},
    time::Timer,
    tls::{
        AppProtocol, TLSTCPListenerHandle, TLSTCPReadHandle, TLSTCPServer, TLSTCPTimeoutHandle, TLSTCPTransport,
        TLSTCPUpgradeHandle, TLSTCPWriteHandle, TimeoutKind,
    },
    tls_config::{TLSConfig, TLSConfigKind},
    udp::{UDPReadHandle, UDPTransport, UDPWriteHandle},
    utils::WriteChunk,
};

enum IOHandle {
    Py(Arc<Mutex<PyHandleData>>),
    PySock(Arc<Mutex<PySockHandleData>>),
    TCPListener(TCPListenerHandleData),
    TCPStream(Py<TCPTransport>),
    TLSTCPStream(Py<TLSTCPTransport>),
    TLSTCPListener(TLSTCPListenerHandleData),
    UDPSocket(Py<UDPTransport>),
}

//: We use a single poller registration strategy.
//  The pointer-token and deferred-release scheme is adapted from TonIO
//
//  source: https://github.com/gi0baro/tonio, `src/runtime.rs`
//  copyright: Giovanni Barillari
pub(crate) struct IORegistration {
    pub(crate) sched: ScheduledIO,
    handle: IOHandle,
}

pub(crate) struct PyHandleData {
    pub fd: i32,
    interest: Interest,
    pub cbr: Option<Py<CBHandle>>,
    pub cbw: Option<Py<CBHandle>>,
}

struct TCPListenerHandleData {
    source: Source,
    server: TCPServerRef,
}

struct TLSTCPListenerHandleData {
    fd: usize,
    server: Py<TLSTCPServer>,
    queued: Arc<AtomicBool>,
}

pub struct EventLoopRunState {
    buf: Box<[u8]>,
    events: event::Events,
    pub read_buf: Box<[u8]>,
    pub iovecs: Vec<libc::iovec>,
    ready: VecDeque<BoxedHandle>,
    tick_last: u128,
}

#[pyclass(frozen, subclass, module = "rloop._rloop")]
pub struct EventLoop {
    idle: atomic::AtomicBool,
    io: Mutex<Poll>,
    waker: Arc<Waker>,
    handles_fd: papaya::HashMap<usize, Arc<IORegistration>>,
    io_pending_release: Mutex<Vec<Arc<IORegistration>>>,
    io_needs_release: atomic::AtomicBool,
    handles_ready: Mutex<VecDeque<BoxedHandle>>,
    handles_sched: Mutex<BinaryHeap<Timer>>,
    epoch: Instant,
    counter_ready: atomic::AtomicUsize,
    ssock: RwLock<Option<(socket2::Socket, socket2::Socket)>>,
    closed: atomic::AtomicBool,
    exc_handler: RwLock<Py<PyAny>>,
    exception_handler: RwLock<Py<PyAny>>,
    executor: RwLock<Py<PyAny>>,
    sig_handlers: papaya::HashMap<u8, Py<CBHandle>>,
    sig_listening: atomic::AtomicBool,
    sig_loop_handled: atomic::AtomicBool,
    sig_wfd: RwLock<Py<PyAny>>,
    stopping: atomic::AtomicBool,
    shutdown_called_asyncgens: atomic::AtomicBool,
    shutdown_called_executor: atomic::AtomicBool,
    ssock_r: RwLock<Py<PyAny>>,
    ssock_w: RwLock<Py<PyAny>>,
    task_factory: RwLock<Py<PyAny>>,
    tcp_lstreams: papaya::HashMap<usize, papaya::HashSet<usize>>,
    tcp_transports: papaya::HashMap<usize, Py<TCPTransport>>,
    tls_transports: papaya::HashMap<usize, Py<TLSTCPTransport>>,
    tls_upgraded: papaya::HashMap<usize, papaya::HashMap<usize, Py<TLSTCPTransport>>>,
    udp_transports: papaya::HashMap<usize, Py<UDPTransport>>,
    thread_id: atomic::AtomicI64,
    watcher_child: RwLock<Py<PyAny>>,
    #[pyo3(get)]
    _asyncgens: Py<PyAny>,
    #[pyo3(get)]
    _base_ctx: Py<PyAny>,
}

impl EventLoop {
    #[inline]
    fn step(&self, py: Python, state: &mut EventLoopRunState) -> std::result::Result<(), std::io::Error> {
        if self.io_needs_release.swap(false, atomic::Ordering::Acquire) {
            self.io_pending_release.lock().unwrap().clear();
        }

        let mut sched_time: Option<u64> = None;
        let mut skip_poll = false;

        // compute poll timeout based on scheduled work
        if self.counter_ready.load(atomic::Ordering::Acquire) > 0 {
            sched_time = Some(0);
            // we want to skip polling when unnecessary:
            // if work is ready we check the time since last poll and skip for max 250μs
            let tick = Instant::now().duration_since(self.epoch).as_micros();
            if (tick - state.tick_last) < 250 {
                skip_poll = true;
            }
        } else {
            let guard_sched = self.handles_sched.lock().unwrap();
            if let Some(timer) = guard_sched.peek() {
                let tick = Instant::now().duration_since(self.epoch).as_micros();
                // NOTE: an already-due timer (when <= tick) must produce a non-blocking poll,
                //       so we fall through to the timer block in this same step. Leaving
                //       `sched_time` as `None` here would block `poll` indefinitely until
                //       unrelated I/O woke us, stranding the due timer.
                sched_time = Some(if timer.when > tick {
                    (timer.when - tick) as u64
                } else {
                    0
                });
            }
        }

        // I/O
        let poll_result = if skip_poll {
            Ok(())
        } else {
            let idle_swap = !matches!(sched_time, Some(0));
            if idle_swap {
                self.idle.store(true, atomic::Ordering::Release);
            }
            let res = py.detach(|| {
                let mut io = self.io.lock().unwrap();
                let res = io.poll(&mut state.events, sched_time.map(Duration::from_micros));
                if idle_swap {
                    self.idle.store(false, atomic::Ordering::Release);
                }
                if let Err(ref err) = res
                    && err.kind() == std::io::ErrorKind::Interrupted
                {
                    // if we got an interrupt, we retry ready events (as we might need to process signals)
                    let _ = io.poll(&mut state.events, Some(Duration::from_millis(0)));
                }
                res
            });
            state.tick_last = Instant::now().duration_since(self.epoch).as_micros();
            res
        };

        let mut cb_handles = mem::take(&mut state.ready);
        {
            let mut guard_cb = self.handles_ready.lock().unwrap();
            mem::swap(&mut *guard_cb, &mut cb_handles);
        }
        self.counter_ready
            .fetch_sub(cb_handles.len(), atomic::Ordering::Release);

        if !skip_poll {
            for event in &state.events {
                // NOTE: cancellation is not necessary as we have custom futures
                match event.token().0 {
                    TOKEN_WAKER => {}
                    TOKEN_SIGNALS => self.handle_io_signals(py, &mut state.buf, &mut cb_handles),
                    token => {
                        let reg = unsafe { &*std::ptr::with_exposed_provenance::<IORegistration>(token) };
                        match &reg.handle {
                            IOHandle::Py(handle) => Self::handle_io_py(event, handle, &mut cb_handles),
                            IOHandle::PySock(handle) => Self::handle_io_pysock(event, handle, &mut cb_handles),
                            IOHandle::TCPListener(handle) => self.handle_io_tcpl(py, handle, &mut cb_handles),
                            IOHandle::TLSTCPListener(handle) => {
                                self.handle_io_tlsl(py, event, &reg.sched, reg, handle, &mut cb_handles);
                            }
                            IOHandle::TCPStream(transport) => {
                                Self::handle_io_tcps(py, event, &reg.sched, transport, &mut cb_handles);
                            }
                            IOHandle::TLSTCPStream(transport) => {
                                Self::handle_io_tlss(py, event, &reg.sched, transport, &mut cb_handles);
                            }
                            IOHandle::UDPSocket(transport) => {
                                Self::handle_io_udp(py, event, &reg.sched, transport, &mut cb_handles);
                            }
                        }
                    }
                }
            }
        }

        // timers
        {
            let mut guard_sched = self.handles_sched.lock().unwrap();
            if let Some(timer) = guard_sched.peek() {
                let tick = Instant::now().duration_since(self.epoch).as_micros();
                if timer.when <= tick {
                    while let Some(timer) = guard_sched.peek() {
                        if timer.when > tick {
                            break;
                        }
                        cb_handles.push_back(guard_sched.pop().unwrap().handle);
                    }
                }
            }
        }

        // callbacks
        while let Some(handle) = cb_handles.pop_front() {
            if !handle.cancelled() {
                handle.run(py, self, state);
            }
        }

        state.ready = cb_handles;

        poll_result
    }

    #[inline(always)]
    fn read_from_sock(&self, socket: &mut socket2::Socket, buf: &mut [u8]) -> usize {
        let mut len = 0;
        loop {
            match socket.read(&mut buf[len..]) {
                Ok(readn) if readn > 0 => len += readn,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
        len
    }

    #[inline]
    fn handle_io_py(event: &event::Event, handle: &Arc<Mutex<PyHandleData>>, handles: &mut VecDeque<BoxedHandle>) {
        let closed = event.is_read_closed() || event.is_write_closed() || event.is_error();
        let guard = handle.lock().unwrap();
        if guard.cbr.is_some() && (event.is_readable() || closed) {
            handles.push_back(Box::new(CBLTHandle {
                data: handle.clone(),
                write: false,
            }));
        }
        if guard.cbw.is_some() && (event.is_writable() || closed) {
            handles.push_back(Box::new(CBLTHandle {
                data: handle.clone(),
                write: true,
            }));
        }
    }

    #[inline]
    fn handle_io_pysock(
        event: &event::Event,
        handle: &Arc<Mutex<PySockHandleData>>,
        handles: &mut VecDeque<BoxedHandle>,
    ) {
        let guard = handle.lock().unwrap();
        if guard.reader.is_some() && event.is_readable() {
            handles.push_back(Box::new(PySockOpHandle {
                data: handle.clone(),
                write: false,
            }));
        }
        if guard.writer.is_some() && event.is_writable() {
            handles.push_back(Box::new(PySockOpHandle {
                data: handle.clone(),
                write: true,
            }));
        }
    }

    #[inline]
    fn handle_io_tcpl(&self, py: Python, handle: &TCPListenerHandleData, handles: &mut VecDeque<BoxedHandle>) {
        if let Source::TCPListener(listener) = &handle.source {
            let transports = self.tcp_transports.pin();
            let streams = self.tcp_lstreams.pin();
            let lstreams = streams.get(&handle.server.fd).unwrap().pin();
            while let Ok((stream, _)) = listener.accept() {
                let fd = stream.as_raw_fd() as usize;
                let (pytransport, stream_handle) = handle.server.new_stream(py, stream);

                #[allow(clippy::cast_possible_wrap)]
                let reg = Arc::new(IORegistration {
                    sched: ScheduledIO::new(fd as i32, true, false),
                    handle: IOHandle::TCPStream(pytransport.clone_ref(py)),
                });
                pytransport.borrow(py).io_attach(&reg);
                transports.insert(fd, pytransport);
                lstreams.insert(fd);

                #[allow(clippy::cast_possible_wrap)]
                let mut source = Source::FD(fd as i32);
                _ = self.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE);
                handles.push_back(stream_handle);
            }
            return;
        }
        unreachable!()
    }

    #[inline]
    fn handle_io_tlsl(
        &self,
        py: Python,
        event: &event::Event,
        sched: &ScheduledIO,
        reg: &IORegistration,
        handle: &TLSTCPListenerHandleData,
        handles_ready: &mut VecDeque<BoxedHandle>,
    ) {
        let Some(reg) = self
            .handles_fd
            .pin()
            .get(&handle.fd)
            .filter(|current| std::ptr::eq(Arc::as_ptr(current), reg))
            .map(Arc::clone)
        else {
            return;
        };
        if event.is_readable() || event.is_read_closed() || event.is_error() {
            if sched.armed_r() && !handle.queued.swap(true, atomic::Ordering::AcqRel) {
                handles_ready.push_back(Box::new(TLSTCPListenerHandle {
                    server: handle.server.clone_ref(py),
                    fd: handle.fd,
                    registration: Arc::downgrade(&reg),
                    queued: handle.queued.clone(),
                }));
            } else {
                sched.set_ready_r();
            }
        }
    }

    #[inline]
    fn handle_io_tcps(
        py: Python,
        event: &event::Event,
        sched: &ScheduledIO,
        transport: &Py<TCPTransport>,
        handles_ready: &mut VecDeque<BoxedHandle>,
    ) {
        if event.is_readable() {
            if sched.armed_r() {
                handles_ready.push_back(Box::new(TCPReadHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_r();
            }
        }
        if event.is_writable() {
            if sched.armed_w() {
                handles_ready.push_back(Box::new(TCPWriteHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_w();
            }
        }
    }

    #[inline]
    fn handle_io_tlss(
        py: Python,
        event: &event::Event,
        sched: &ScheduledIO,
        transport: &Py<TLSTCPTransport>,
        handles_ready: &mut VecDeque<BoxedHandle>,
    ) {
        if event.is_readable() || event.is_read_closed() || event.is_error() {
            if sched.armed_r() && transport.borrow(py).claim_read_handle() {
                handles_ready.push_back(Box::new(TLSTCPReadHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_r();
            }
        }
        if event.is_writable() || event.is_write_closed() || event.is_error() {
            if sched.armed_w() {
                handles_ready.push_back(Box::new(TLSTCPWriteHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_w();
            }
        }
    }

    #[inline]
    fn handle_io_udp(
        py: Python,
        event: &event::Event,
        sched: &ScheduledIO,
        transport: &Py<UDPTransport>,
        handles_ready: &mut VecDeque<BoxedHandle>,
    ) {
        if event.is_readable() {
            if sched.armed_r() {
                handles_ready.push_back(Box::new(UDPReadHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_r();
            }
        }
        if event.is_writable() {
            if sched.armed_w() {
                handles_ready.push_back(Box::new(UDPWriteHandle {
                    transport: transport.clone_ref(py),
                }));
            } else {
                sched.set_ready_w();
            }
        }
    }

    #[inline]
    fn handle_io_signals(&self, py: Python, buf: &mut [u8], handles_ready: &mut VecDeque<BoxedHandle>) {
        let mut sock_guard = self.ssock.write().unwrap();
        if let Some((socket, _)) = sock_guard.as_mut() {
            let read = self.read_from_sock(socket, buf);
            if read > 0 && self.sig_listening.load(atomic::Ordering::Relaxed) {
                for sig in &buf[..read] {
                    self.sig_handle(py, *sig, handles_ready);
                }
            }
        }
    }

    #[inline]
    fn sig_handle(&self, py: Python, sig: u8, handles_ready: &mut VecDeque<BoxedHandle>) {
        if let Some(handle) = self.sig_handlers.pin().get(&sig) {
            self.sig_loop_handled.store(true, atomic::Ordering::Relaxed);

            if handle.cancelled() {
                self._sig_rem(sig);
            } else {
                handles_ready.push_back(Box::new(handle.clone_ref(py)));
            }
        }
    }

    #[inline(always)]
    fn wake(&self) {
        if self.idle.load(atomic::Ordering::Acquire) {
            _ = self.waker.wake();
        }
    }

    fn io_register(&self, reg: &Arc<IORegistration>, source: &mut Source, interest: Interest) -> std::io::Result<()> {
        let token = Token(Arc::as_ptr(reg).expose_provenance());
        {
            let guard_poll = self.io.lock().unwrap();
            guard_poll.registry().register(source, token, interest)?;
        }
        {
            let map = self.handles_fd.pin();
            #[allow(clippy::cast_sign_loss)]
            if let Some(old) = map.insert(reg.sched.fd as usize, reg.clone()) {
                self.io_pending_release.lock().unwrap().push(old.clone());
                self.io_needs_release.store(true, atomic::Ordering::Release);
            }
        }
        Ok(())
    }

    fn io_reregister(&self, reg: &Arc<IORegistration>, interest: Interest) {
        let token = Token(Arc::as_ptr(reg).expose_provenance());
        let mut source = Source::FD(reg.sched.fd);
        let guard_poll = self.io.lock().unwrap();
        _ = guard_poll.registry().reregister(&mut source, token, interest);
    }

    pub(crate) fn io_unregister(&self, fd: usize) -> bool {
        let Some(reg) = ({
            let map = self.handles_fd.pin();
            map.remove(&fd).map(Arc::clone)
        }) else {
            return false;
        };
        {
            let mut source = Source::FD(reg.sched.fd);
            let guard_poll = self.io.lock().unwrap();
            _ = guard_poll.registry().deregister(&mut source);
        }
        self.io_pending_release.lock().unwrap().push(reg);
        self.io_needs_release.store(true, atomic::Ordering::Release);
        true
    }

    fn tls_fd_prepare(&self, fd: usize) -> PyResult<()> {
        if self.tls_transports.pin().contains_key(&fd) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "File descriptor is used by a TLS transport",
            ));
        }
        let existing = self.handles_fd.pin().get(&fd).map(Arc::clone);
        let Some(reg) = existing else {
            return Ok(());
        };
        match &reg.handle {
            IOHandle::PySock(data) => {
                let guard = data.lock().unwrap();
                if guard.reader.is_some() || guard.writer.is_some() {
                    return Err(pyo3::exceptions::PyRuntimeError::new_err(
                        "File descriptor has a pending socket operation",
                    ));
                }
                drop(guard);
                self.io_unregister(fd);
            }
            _ => {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "File descriptor is used by another handle",
                ));
            }
        }
        Ok(())
    }

    fn tls_fd_prepare_owned(&self, fd: usize, transport: &Py<TLSTCPTransport>) -> PyResult<()> {
        if self
            .tls_transports
            .pin()
            .get(&fd)
            .is_some_and(|current| current.as_ptr() == transport.as_ptr())
        {
            return Ok(());
        }
        self.tls_fd_prepare(fd)
    }

    #[inline(always)]
    fn sock_ref_valid(py: Python, sock_ref: Option<&Py<PyAny>>, sock: &Bound<PyAny>) -> bool {
        match sock_ref {
            Some(wref) => wref.call0(py).is_ok_and(|obj| obj.as_ptr() == sock.as_ptr()),
            None => false,
        }
    }

    fn sock_op_add(&self, py: Python, fd: usize, sock: &Bound<PyAny>, op: PySockOp, write: bool) -> PyResult<()> {
        let map = self.handles_fd.pin();
        if let Some(reg) = map.get(&fd) {
            match &reg.handle {
                IOHandle::PySock(handle) => {
                    let mut guard = handle.lock().unwrap();
                    if EventLoop::sock_ref_valid(py, guard.sock_ref.as_ref(), sock) {
                        let slot = match write {
                            true => &mut guard.writer,
                            false => &mut guard.reader,
                        };
                        if slot.is_some() {
                            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                                "File descriptor {fd} already has a pending socket operation"
                            )));
                        }
                        *slot = Some(op);
                        return Ok(());
                    }
                    drop(guard);
                    self.io_unregister(fd);
                }
                _ => {
                    return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                        "File descriptor {fd} is used by another handle"
                    )));
                }
            }
        }

        let sock_ref = unsafe {
            Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyWeakref_NewRef(sock.as_ptr(), std::ptr::null_mut()))
        }
        .map_or_else(
            |_| {
                unsafe { pyo3::ffi::PyErr_Clear() };
                None
            },
            |v| Some(v.unbind()),
        );

        #[allow(clippy::cast_possible_wrap)]
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, false, false),
            handle: IOHandle::PySock(Arc::new(Mutex::new(PySockHandleData::new(
                fd as i32, sock_ref, op, write,
            )))),
        });

        #[allow(clippy::cast_possible_wrap)]
        let mut source = Source::FD(fd as i32);
        self.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE)?;

        Ok(())
    }

    pub(crate) fn tcp_listener_add(&self, listener: TcpListener, server: TCPServerRef) {
        let fd = listener.as_raw_fd() as usize;

        #[allow(clippy::cast_possible_wrap)]
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::TCPListener(TCPListenerHandleData {
                source: Source::TCPListener(listener),
                server,
            }),
        });
        self.tcp_lstreams.pin().insert(fd, papaya::HashSet::new());

        #[allow(clippy::cast_possible_wrap)]
        let mut source = Source::FD(fd as i32);
        _ = self.io_register(&reg, &mut source, Interest::READABLE);
    }

    pub(crate) fn tcp_listener_rem(&self, fd: usize) -> bool {
        self.tcp_lstreams.pin().remove(&fd);
        self.io_unregister(fd)
    }

    #[allow(clippy::cast_possible_wrap)]
    pub(crate) fn tls_listener_reserve(
        &self,
        server: &Py<TLSTCPServer>,
        py: Python,
        fd: usize,
        queued: Arc<AtomicBool>,
    ) -> PyResult<Arc<IORegistration>> {
        self.tls_fd_prepare(fd)?;
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::TLSTCPListener(TLSTCPListenerHandleData {
                fd,
                server: server.clone_ref(py),
                queued,
            }),
        });
        let old = self.handles_fd.pin().insert(fd, reg.clone()).cloned();
        if let Some(old) = old {
            self.io_pending_release.lock().unwrap().push(old);
            self.io_needs_release.store(true, atomic::Ordering::Release);
        }
        Ok(reg)
    }

    pub(crate) fn tls_listener_arm(&self, reg: &Arc<IORegistration>) -> PyResult<()> {
        let token = Token(Arc::as_ptr(reg).expose_provenance());
        let mut source = Source::FD(reg.sched.fd);
        let guard = self.io.lock().unwrap();
        guard.registry().register(&mut source, token, Interest::READABLE)?;
        Ok(())
    }

    pub(crate) fn tls_listener_rem(&self, fd: usize, reg: &Arc<IORegistration>) -> bool {
        let current =
            self.handles_fd.pin().get(&fd).is_some_and(|current| {
                Arc::ptr_eq(current, reg) && matches!(current.handle, IOHandle::TLSTCPListener(_))
            });
        if current {
            self.io_unregister(fd);
            true
        } else {
            false
        }
    }

    pub(crate) fn tls_listener_current(&self, fd: usize, reg: &Arc<IORegistration>) -> bool {
        self.handles_fd
            .pin()
            .get(&fd)
            .is_some_and(|current| Arc::ptr_eq(current, reg) && matches!(current.handle, IOHandle::TLSTCPListener(_)))
    }

    #[inline(always)]
    pub(crate) fn tcp_stream_close(&self, py: Python, fd: usize) {
        self.io_unregister(fd);
        if let Some(transport) = self.tcp_transports.pin().remove(&fd)
            && let Some(lfd) = transport.borrow(py).lfd
        {
            self.tcp_lstreams.pin().get(&lfd).map(|v| v.pin().remove(&fd));
        }
    }

    #[inline(always)]
    pub(crate) fn get_tcp_transport(&self, fd: usize, py: Python) -> Option<Py<TCPTransport>> {
        self.tcp_transports.pin().get(&fd).map(|v| v.clone_ref(py))
    }

    pub(crate) fn tls_stream_close(&self, _py: Python, fd: usize, reg: &Arc<IORegistration>) {
        let current = self
            .handles_fd
            .pin()
            .get(&fd)
            .is_some_and(|current| Arc::ptr_eq(current, reg));
        if current {
            self.io_unregister(fd);
        }
        let remove = self
            .tls_transports
            .pin()
            .get(&fd)
            .is_some_and(|transport| match &reg.handle {
                IOHandle::TLSTCPStream(expected) => expected.as_ptr() == transport.as_ptr(),
                _ => false,
            });
        if remove {
            self.tls_transports.pin().remove(&fd);
        }
    }

    pub(crate) fn get_tls_transport(&self, fd: usize, py: Python) -> Option<Py<TLSTCPTransport>> {
        self.tls_transports.pin().get(&fd).map(|v| v.clone_ref(py))
    }

    pub(crate) fn tls_upgraded_track(&self, py: Python, lfd: usize, fd: usize, transport: &Py<TLSTCPTransport>) {
        if self.tls_upgraded.pin().get(&lfd).is_none() {
            self.tls_upgraded.pin().insert(lfd, papaya::HashMap::new());
        }
        if let Some(clients) = self.tls_upgraded.pin().get(&lfd) {
            clients.pin().insert(fd, transport.clone_ref(py));
        }
    }

    pub(crate) fn tls_upgraded_untrack(&self, py: Python, fd: usize, transport: &Py<TLSTCPTransport>) {
        let Some(lfd) = transport.borrow(py).plain_lfd() else {
            return;
        };
        let remove = {
            let upgraded = self.tls_upgraded.pin();
            let Some(clients) = upgraded.get(&lfd) else {
                return;
            };
            clients
                .pin()
                .get(&fd)
                .is_some_and(|current| current.as_ptr() == transport.as_ptr())
        };
        if remove && let Some(clients) = self.tls_upgraded.pin().get(&lfd) {
            clients.pin().remove(&fd);
        }
    }

    pub(crate) fn tls_upgraded_close(&self, py: Python, lfd: usize) {
        self.tls_upgraded_apply(py, lfd, true);
    }

    pub(crate) fn tls_upgraded_abort(&self, py: Python, lfd: usize) {
        self.tls_upgraded_apply(py, lfd, false);
    }

    fn tls_upgraded_apply(&self, py: Python, lfd: usize, close: bool) {
        let Some(listener) = self
            .handles_fd
            .pin()
            .get(&lfd)
            .map(Arc::clone)
            .filter(|reg| matches!(reg.handle, IOHandle::TCPListener(_)))
        else {
            return;
        };
        let transports = {
            let upgraded = self.tls_upgraded.pin();
            let Some(clients) = upgraded.get(&lfd) else {
                return;
            };
            clients
                .pin()
                .values()
                .filter(|transport| transport.borrow(py).plain_listener_matches(&listener))
                .map(|transport| transport.clone_ref(py))
                .collect::<Vec<_>>()
        };
        for transport in transports {
            if close {
                if let Err(err) = TLSTCPTransport::close(transport.clone_ref(py), py) {
                    let ctx = LogExc::cb_handle(
                        err,
                        "TLS upgraded client close failed".into(),
                        transport.clone_ref(py).into_any(),
                    );
                    _ = self.log_exception(py, ctx);
                }
            } else {
                TLSTCPTransport::finish(&transport, py, None);
            }
        }
    }

    pub(crate) fn tls_stream_close_unregistered(&self, fd: usize, transport: &Py<TLSTCPTransport>) {
        let remove = self
            .tls_transports
            .pin()
            .get(&fd)
            .is_some_and(|current| current.as_ptr() == transport.as_ptr());
        if remove {
            self.tls_transports.pin().remove(&fd);
        }
    }

    pub(crate) fn with_tcp_listener_streams<T>(&self, fd: usize, func: T)
    where
        T: FnOnce(&papaya::HashSet<usize>),
    {
        if let Some(streams_ref) = self.tcp_lstreams.pin().get(&fd) {
            func(streams_ref);
        }
    }

    #[inline]
    pub(crate) fn udp_socket_close(&self, fd: usize) {
        self.io_unregister(fd);
        self.udp_transports.pin().remove(&fd);
    }

    pub(crate) fn log_exception(&self, py: Python, ctx: LogExc) -> PyResult<Py<PyAny>> {
        let handler = self.exc_handler.read().unwrap();
        handler.call1(
            py,
            (
                log_exc_to_py_ctx(py, ctx),
                self.exception_handler.read().unwrap().clone_ref(py),
            ),
        )
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule0(&self, callback: Py<PyAny>, context: Option<Py<PyAny>>) -> Result<()> {
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new0(callback, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        {
            let mut guard = self
                .handles_ready
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push_back(Box::new(handle));
        }
        self.counter_ready.fetch_add(1, atomic::Ordering::Release);
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule1(&self, callback: Py<PyAny>, arg: Py<PyAny>, context: Option<Py<PyAny>>) -> Result<()> {
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new1(callback, arg, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        {
            let mut guard = self
                .handles_ready
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push_back(Box::new(handle));
        }
        self.counter_ready.fetch_add(1, atomic::Ordering::Release);
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule(&self, callback: Py<PyAny>, args: Py<PyAny>, context: Option<Py<PyAny>>) -> Result<()> {
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new(callback, args, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        {
            let mut guard = self
                .handles_ready
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push_back(Box::new(handle));
        }
        self.counter_ready.fetch_add(1, atomic::Ordering::Release);
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule_later0(&self, delay: Duration, callback: Py<PyAny>, context: Option<Py<PyAny>>) -> Result<()> {
        let when = (Instant::now().duration_since(self.epoch) + delay).as_micros();
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new0(callback, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        let timer = Timer {
            handle: Box::new(handle),
            when,
        };
        {
            let mut guard = self
                .handles_sched
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push(timer);
        }
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule_later1(
        &self,
        delay: Duration,
        callback: Py<PyAny>,
        arg: Py<PyAny>,
        context: Option<Py<PyAny>>,
    ) -> Result<()> {
        let when = (Instant::now().duration_since(self.epoch) + delay).as_micros();
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new1(callback, arg, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        let timer = Timer {
            handle: Box::new(handle),
            when,
        };
        {
            let mut guard = self
                .handles_sched
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push(timer);
        }
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule_later(
        &self,
        delay: Duration,
        callback: Py<PyAny>,
        args: Py<PyAny>,
        context: Option<Py<PyAny>>,
    ) -> Result<()> {
        let when = (Instant::now().duration_since(self.epoch) + delay).as_micros();
        let handle = Python::attach(|py| {
            Py::new(
                py,
                CBHandle::new(callback, args, context.unwrap_or_else(|| self._base_ctx.clone_ref(py))),
            )
        })?;
        let timer = Timer {
            handle: Box::new(handle),
            when,
        };
        {
            let mut guard = self
                .handles_sched
                .lock()
                .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
            guard.push(timer);
        }
        self.wake();

        Ok(())
    }

    #[allow(clippy::missing_errors_doc)]
    pub fn schedule_handle(&self, handle: impl Handle + Send + 'static, delay: Option<Duration>) -> Result<()> {
        match delay {
            Some(delay) => {
                let when = (Instant::now().duration_since(self.epoch) + delay).as_micros();
                let timer = Timer {
                    handle: Box::new(handle),
                    when,
                };
                {
                    let mut guard = self
                        .handles_sched
                        .lock()
                        .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
                    guard.push(timer);
                }
            }
            None => {
                {
                    let mut guard = self
                        .handles_ready
                        .lock()
                        .map_err(|_| anyhow::anyhow!("lock acquisition failed"))?;
                    guard.push_back(Box::new(handle));
                }
                self.counter_ready.fetch_add(1, atomic::Ordering::Release);
            }
        }
        self.wake();

        Ok(())
    }
}

impl EventLoop {
    fn tls_stream_schedule(
        &self,
        pytransport: &Py<TLSTCPTransport>,
        py: Python,
        reg: &Arc<IORegistration>,
        handshake_timeout: Duration,
        initial_read: bool,
    ) -> PyResult<()> {
        let fd = pytransport.borrow(py).fd;
        let flag = Arc::new(atomic::AtomicBool::new(false));
        pytransport.borrow(py).set_handshake_timer(flag.clone());
        let timeout_handle = TLSTCPTimeoutHandle {
            kind: TimeoutKind::Handshake,
            fd,
            registration: Arc::downgrade(reg),
            flag,
            timeout: handshake_timeout,
        };
        if let Err(err) = self.schedule_handle(timeout_handle, Some(handshake_timeout)) {
            let pyerr = PyErr::from(err);
            TLSTCPTransport::finish(pytransport, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        if let Err(err) = self.schedule_handle(
            TLSTCPWriteHandle {
                transport: pytransport.clone_ref(py),
            },
            None,
        ) {
            let pyerr = PyErr::from(err);
            TLSTCPTransport::finish(pytransport, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        if initial_read
            && let Err(err) = self.schedule_handle(
                TLSTCPReadHandle {
                    transport: pytransport.clone_ref(py),
                },
                None,
            )
        {
            let pyerr = PyErr::from(err);
            TLSTCPTransport::finish(pytransport, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        Ok(())
    }

    #[allow(clippy::cast_possible_wrap)]
    pub(crate) fn tls_stream_register(
        &self,
        pytransport: &Py<TLSTCPTransport>,
        py: Python,
        handshake_timeout: Duration,
        initial_read: bool,
        server: Option<Py<TLSTCPServer>>,
    ) -> PyResult<()> {
        let fd = pytransport.borrow(py).fd;
        if let Err(err) = self.tls_fd_prepare(fd) {
            let pyerr = err;
            TLSTCPTransport::finish(pytransport, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::TLSTCPStream(pytransport.clone_ref(py)),
        });
        pytransport.borrow(py).io_attach(&reg);
        self.tls_transports.pin().insert(fd, pytransport.clone_ref(py));
        let mut source = Source::FD(fd as i32);
        if let Err(err) = self.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE) {
            let pyerr = PyErr::from(err);
            TLSTCPTransport::finish(pytransport, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        if let Some(server) = server {
            server.borrow(py).track(py, fd, pytransport);
        }
        self.tls_stream_schedule(pytransport, py, &reg, handshake_timeout, initial_read)
    }
    #[allow(clippy::cast_possible_wrap)]
    pub(crate) fn tls_stream_activate(
        &self,
        pytransport: &Py<TLSTCPTransport>,
        py: Python,
        handshake_timeout: Duration,
    ) -> PyResult<()> {
        if !pytransport.borrow(py).is_handshaking() {
            return Ok(());
        }
        let fd = pytransport.borrow(py).fd;
        if let Some(current) = self.handles_fd.pin().get(&fd) {
            let owned = match &current.handle {
                IOHandle::TLSTCPStream(transport) => transport.as_ptr() == pytransport.as_ptr(),
                _ => false,
            };
            if owned {
                return Ok(());
            }
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "File descriptor is used by another handle during TLS activation",
            ));
        }
        self.tls_fd_prepare_owned(fd, pytransport)?;
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::TLSTCPStream(pytransport.clone_ref(py)),
        });
        pytransport.borrow(py).io_attach(&reg);
        let mut source = Source::FD(fd as i32);
        self.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE)?;
        self.tls_stream_schedule(pytransport, py, &reg, handshake_timeout, true)
    }
}

#[pymethods]
impl EventLoop {
    #[new]
    fn new(py: Python) -> PyResult<Self> {
        let poll = Poll::new()?;
        let waker = Waker::new(poll.registry(), Token(TOKEN_WAKER))?;

        Ok(Self {
            idle: atomic::AtomicBool::new(false),
            io: Mutex::new(poll),
            waker: Arc::new(waker),
            handles_fd: papaya::HashMap::with_capacity(128),
            io_pending_release: Mutex::new(Vec::new()),
            io_needs_release: atomic::AtomicBool::new(false),
            handles_ready: Mutex::new(VecDeque::with_capacity(128)),
            handles_sched: Mutex::new(BinaryHeap::with_capacity(32)),
            epoch: Instant::now(),
            counter_ready: atomic::AtomicUsize::new(0),
            ssock: RwLock::new(None),
            closed: atomic::AtomicBool::new(false),
            exc_handler: RwLock::new(py.None()),
            exception_handler: RwLock::new(py.None()),
            executor: RwLock::new(py.None()),
            sig_handlers: papaya::HashMap::with_capacity(32),
            sig_listening: atomic::AtomicBool::new(false),
            sig_loop_handled: atomic::AtomicBool::new(false),
            sig_wfd: RwLock::new(py.None()),
            stopping: atomic::AtomicBool::new(false),
            shutdown_called_asyncgens: atomic::AtomicBool::new(false),
            shutdown_called_executor: atomic::AtomicBool::new(false),
            ssock_r: RwLock::new(py.None()),
            ssock_w: RwLock::new(py.None()),
            task_factory: RwLock::new(py.None()),
            tcp_lstreams: papaya::HashMap::with_capacity(32),
            tcp_transports: papaya::HashMap::with_capacity(1024),
            tls_transports: papaya::HashMap::with_capacity(1024),
            tls_upgraded: papaya::HashMap::with_capacity(32),
            udp_transports: papaya::HashMap::with_capacity(1024),
            thread_id: atomic::AtomicI64::new(0),
            watcher_child: RwLock::new(py.None()),
            _asyncgens: weakset(py)?.unbind(),
            _base_ctx: copy_context(py),
        })
    }

    #[getter(_clock)]
    fn _get_clock(&self) -> u128 {
        Instant::now().duration_since(self.epoch).as_micros()
    }

    #[getter(_thread_id)]
    fn _get_thread_id(&self) -> i64 {
        self.thread_id.load(atomic::Ordering::Relaxed)
    }

    #[setter(_thread_id)]
    fn _set_thread_id(&self, val: i64) {
        self.thread_id.store(val, atomic::Ordering::Relaxed);
    }

    #[getter(_closed)]
    fn _get_closed(&self) -> bool {
        self.closed.load(atomic::Ordering::Acquire)
    }

    #[setter(_closed)]
    fn _set_closed(&self, val: bool) {
        self.closed.store(val, atomic::Ordering::Release);
    }

    #[getter(_stopping)]
    fn _get_stopping(&self) -> bool {
        self.stopping.load(atomic::Ordering::Acquire)
    }

    #[setter(_stopping)]
    fn _set_stopping(&self, val: bool) {
        self.stopping.store(val, atomic::Ordering::Release);
    }

    #[getter(_asyncgens_shutdown_called)]
    fn _get_asyncgens_shutdown_called(&self) -> bool {
        self.shutdown_called_asyncgens.load(atomic::Ordering::Relaxed)
    }

    #[setter(_asyncgens_shutdown_called)]
    fn _set_asyncgens_shutdown_called(&self, val: bool) {
        self.shutdown_called_asyncgens.store(val, atomic::Ordering::Relaxed);
    }

    #[getter(_default_executor)]
    fn _get_default_executor(&self, py: Python) -> Py<PyAny> {
        self.executor.read().unwrap().clone_ref(py)
    }

    #[setter(_default_executor)]
    fn _set_default_executor(&self, val: Py<PyAny>) {
        let mut guard = self.executor.write().unwrap();
        *guard = val;
    }

    #[getter(_exc_handler)]
    fn _get_exc_handler(&self, py: Python) -> Py<PyAny> {
        self.exc_handler.read().unwrap().clone_ref(py)
    }

    #[setter(_exc_handler)]
    fn _set_exc_handler(&self, val: Py<PyAny>) {
        let mut guard = self.exc_handler.write().unwrap();
        *guard = val;
    }

    #[getter(_exception_handler)]
    fn _get_exception_handler(&self, py: Python) -> Py<PyAny> {
        self.exception_handler.read().unwrap().clone_ref(py)
    }

    #[setter(_exception_handler)]
    fn _set_exception_handler(&self, val: Py<PyAny>) {
        let mut guard = self.exception_handler.write().unwrap();
        *guard = val;
    }

    #[getter(_executor_shutdown_called)]
    fn _get_executor_shutdown_called(&self) -> bool {
        self.shutdown_called_executor.load(atomic::Ordering::Relaxed)
    }

    #[setter(_executor_shutdown_called)]
    fn _set_executor_shutdown_called(&self, val: bool) {
        self.shutdown_called_executor.store(val, atomic::Ordering::Relaxed);
    }

    #[getter(_sig_listening)]
    fn _get_sig_listening(&self) -> bool {
        self.sig_listening.load(atomic::Ordering::Relaxed)
    }

    #[setter(_sig_listening)]
    fn _set_sig_listening(&self, val: bool) {
        self.sig_listening.store(val, atomic::Ordering::Relaxed);
    }

    #[getter(_sig_wfd)]
    fn _get_sig_wfd(&self, py: Python) -> Py<PyAny> {
        self.sig_wfd.read().unwrap().clone_ref(py)
    }

    #[setter(_sig_wfd)]
    fn _set_sig_wfd(&self, val: Py<PyAny>) {
        let mut guard = self.sig_wfd.write().unwrap();
        *guard = val;
    }

    #[getter(_ssock_r)]
    fn _get_ssock_r(&self, py: Python) -> Py<PyAny> {
        self.ssock_r.read().unwrap().clone_ref(py)
    }

    #[setter(_ssock_r)]
    fn _set_ssock_r(&self, val: Py<PyAny>) {
        let mut guard = self.ssock_r.write().unwrap();
        *guard = val;
    }

    #[getter(_ssock_w)]
    fn _get_ssock_w(&self, py: Python) -> Py<PyAny> {
        self.ssock_w.read().unwrap().clone_ref(py)
    }

    #[setter(_ssock_w)]
    fn _set_ssock_w(&self, val: Py<PyAny>) {
        let mut guard = self.ssock_w.write().unwrap();
        *guard = val;
    }

    #[getter(_task_factory)]
    fn _get_task_factory(&self, py: Python) -> Py<PyAny> {
        self.task_factory.read().unwrap().clone_ref(py)
    }

    #[setter(_task_factory)]
    fn _set_task_factory(&self, factory: Py<PyAny>) {
        let mut guard = self.task_factory.write().unwrap();
        *guard = factory;
    }

    #[getter(_watcher_child)]
    fn _get_watcher_child(&self, py: Python) -> Py<PyAny> {
        self.watcher_child.read().unwrap().clone_ref(py)
    }

    #[setter(_watcher_child)]
    fn _set_watcher_child(&self, factory: Py<PyAny>) {
        let mut guard = self.watcher_child.write().unwrap();
        *guard = factory;
    }

    fn _ssock_set(&self, fd_r: usize, fd_w: usize) -> PyResult<()> {
        {
            let mut guard = self.ssock.write().unwrap();
            *guard = Some(unsafe {
                (
                    #[allow(clippy::cast_possible_wrap)]
                    socket2::Socket::from_raw_fd(fd_r as i32),
                    #[allow(clippy::cast_possible_wrap)]
                    socket2::Socket::from_raw_fd(fd_w as i32),
                )
            });
        }

        let mut source = Source::FD(fd_r.try_into()?);

        {
            let guard_poll = self.io.lock().unwrap();
            guard_poll
                .registry()
                .register(&mut source, Token(TOKEN_SIGNALS), Interest::READABLE)?;
        }

        Ok(())
    }

    fn _ssock_del(&self, fd_r: usize) -> PyResult<()> {
        {
            #[allow(clippy::cast_possible_wrap)]
            let mut source = Source::FD(fd_r as i32);
            let guard_poll = self.io.lock().unwrap();
            guard_poll.registry().deregister(&mut source)?;
        }
        self.ssock.write().unwrap().take();

        Ok(())
    }

    #[pyo3(signature = (callback, *args, context=None))]
    fn call_soon(
        &self,
        py: Python,
        callback: Py<PyAny>,
        args: &Bound<pyo3::types::PyTuple>,
        context: Option<Py<PyAny>>,
    ) -> Py<PyAny> {
        let context = context.unwrap_or_else(|| copy_context(py));
        let (handle, bhandle) = cb_handle_match_args!(py, callback, args, context);
        {
            let mut guard = self.handles_ready.lock().unwrap();
            guard.push_back(bhandle);
        }
        self.counter_ready.fetch_add(1, atomic::Ordering::Release);

        handle
    }

    #[pyo3(signature = (callback, *args, context=None))]
    fn call_soon_threadsafe(
        &self,
        py: Python,
        callback: Py<PyAny>,
        args: &Bound<pyo3::types::PyTuple>,
        context: Option<Py<PyAny>>,
    ) -> Py<PyAny> {
        let context = context.unwrap_or_else(|| self._base_ctx.clone_ref(py));
        let (handle, bhandle) = cb_handle_match_args!(py, callback, args, context);
        {
            let mut guard = self.handles_ready.lock().unwrap();
            guard.push_back(bhandle);
        }
        self.counter_ready.fetch_add(1, atomic::Ordering::Release);
        self.wake();

        handle
    }

    fn _call_later(
        &self,
        py: Python,
        delay: f64,
        callback: Py<PyAny>,
        args: Py<PyAny>,
        context: Option<Py<PyAny>>,
    ) -> Py<TimerHandle> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let when = Instant::now().duration_since(self.epoch).as_micros() + (delay * 1_000_000.0).round() as u128;
        let handle = Py::new(
            py,
            TimerHandle::new(callback, args, context.unwrap_or_else(|| copy_context(py)), when),
        )
        .unwrap();
        let timer = Timer {
            handle: Box::new(handle.clone_ref(py)),
            when,
        };
        {
            let mut guard = self.handles_sched.lock().unwrap();
            guard.push(timer);
        }

        handle
    }

    #[pyo3(signature = (fd, callback, *args, context=None))]
    fn add_reader(
        &self,
        py: Python,
        fd: usize,
        callback: Py<PyAny>,
        args: Py<PyAny>,
        context: Option<Py<PyAny>>,
    ) -> PyResult<Py<CBHandle>> {
        if self.tls_transports.pin().contains_key(&fd) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "File descriptor is used by a TLS transport",
            ));
        }
        let handle = Py::new(
            py,
            CBHandle::new(callback, args, context.unwrap_or_else(|| copy_context(py))),
        )
        .unwrap();

        let map = self.handles_fd.pin();
        let mut create = true;
        if let Some(reg) = map.get(&fd) {
            match &reg.handle {
                IOHandle::Py(data) => {
                    let mut guard = data.lock().unwrap();
                    guard.cbr = Some(handle.clone_ref(py));
                    let interest = guard.interest | Interest::READABLE;
                    if interest != guard.interest {
                        guard.interest = interest;
                        self.io_reregister(reg, interest);
                    }
                    create = false;
                }
                IOHandle::PySock(data) => {
                    let guard = data.lock().unwrap();
                    if guard.reader.is_some() || guard.writer.is_some() {
                        unreachable!()
                    }
                    drop(guard);
                    self.io_unregister(fd);
                }
                IOHandle::TLSTCPStream(_) | IOHandle::TLSTCPListener(_) => {
                    return Err(pyo3::exceptions::PyRuntimeError::new_err(
                        "File descriptor is used by a TLS transport",
                    ));
                }
                _ => unreachable!(),
            }
        }
        if create {
            #[allow(clippy::cast_possible_wrap)]
            let reg = Arc::new(IORegistration {
                sched: ScheduledIO::new(fd as i32, false, false),
                handle: IOHandle::Py(Arc::new(Mutex::new(PyHandleData {
                    fd: fd as i32,
                    interest: Interest::READABLE,
                    cbr: Some(handle.clone_ref(py)),
                    cbw: None,
                }))),
            });
            #[allow(clippy::cast_possible_wrap)]
            let mut source = Source::FD(fd as i32);
            _ = self.io_register(&reg, &mut source, Interest::READABLE);
        }

        Ok(handle)
    }

    fn remove_reader(&self, _py: Python, fd: usize) -> bool {
        if self.tls_transports.pin().contains_key(&fd) {
            return false;
        }
        let existed;
        let unregister;
        {
            let map = self.handles_fd.pin();
            let Some(reg) = map.get(&fd) else {
                return false;
            };
            let IOHandle::Py(data) = &reg.handle else {
                if matches!(&reg.handle, IOHandle::TLSTCPStream(_) | IOHandle::TLSTCPListener(_)) {
                    return false;
                }
                unreachable!()
            };
            let mut guard = data.lock().unwrap();
            existed = guard.cbr.take().is_some();
            match guard.cbw.is_some() {
                true => {
                    unregister = false;
                    if guard.interest != Interest::WRITABLE {
                        guard.interest = Interest::WRITABLE;
                        self.io_reregister(reg, Interest::WRITABLE);
                    }
                }
                false => unregister = true,
            }
        }
        if unregister {
            self.io_unregister(fd);
        }
        existed
    }

    #[pyo3(signature = (fd, callback, *args, context=None))]
    fn add_writer(
        &self,
        py: Python,
        fd: usize,
        callback: Py<PyAny>,
        args: Py<PyAny>,
        context: Option<Py<PyAny>>,
    ) -> PyResult<Py<CBHandle>> {
        if self.tls_transports.pin().contains_key(&fd) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "File descriptor is used by a TLS transport",
            ));
        }
        let handle = Py::new(
            py,
            CBHandle::new(callback, args, context.unwrap_or_else(|| copy_context(py))),
        )
        .unwrap();

        let map = self.handles_fd.pin();
        let mut create = true;
        if let Some(reg) = map.get(&fd) {
            match &reg.handle {
                IOHandle::Py(data) => {
                    let mut guard = data.lock().unwrap();
                    guard.cbw = Some(handle.clone_ref(py));
                    let interest = guard.interest | Interest::WRITABLE;
                    if interest != guard.interest {
                        guard.interest = interest;
                        self.io_reregister(reg, interest);
                    }
                    create = false;
                }
                IOHandle::PySock(data) => {
                    let guard = data.lock().unwrap();
                    if guard.reader.is_some() || guard.writer.is_some() {
                        unreachable!()
                    }
                    drop(guard);
                    self.io_unregister(fd);
                }
                IOHandle::TLSTCPStream(_) | IOHandle::TLSTCPListener(_) => {
                    return Err(pyo3::exceptions::PyRuntimeError::new_err(
                        "File descriptor is used by a TLS transport",
                    ));
                }
                _ => unreachable!(),
            }
        }
        if create {
            #[allow(clippy::cast_possible_wrap)]
            let reg = Arc::new(IORegistration {
                sched: ScheduledIO::new(fd as i32, false, false),
                handle: IOHandle::Py(Arc::new(Mutex::new(PyHandleData {
                    fd: fd as i32,
                    interest: Interest::WRITABLE,
                    cbr: None,
                    cbw: Some(handle.clone_ref(py)),
                }))),
            });
            #[allow(clippy::cast_possible_wrap)]
            let mut source = Source::FD(fd as i32);
            _ = self.io_register(&reg, &mut source, Interest::WRITABLE);
        }

        Ok(handle)
    }

    fn remove_writer(&self, _py: Python, fd: usize) -> bool {
        if self.tls_transports.pin().contains_key(&fd) {
            return false;
        }
        let existed;
        let unregister;
        {
            let map = self.handles_fd.pin();
            let Some(reg) = map.get(&fd) else {
                return false;
            };
            let IOHandle::Py(data) = &reg.handle else {
                if matches!(&reg.handle, IOHandle::TLSTCPStream(_) | IOHandle::TLSTCPListener(_)) {
                    return false;
                }
                unreachable!()
            };
            let mut guard = data.lock().unwrap();
            existed = guard.cbw.take().is_some();
            match guard.cbr.is_some() {
                true => {
                    unregister = false;
                    if guard.interest != Interest::READABLE {
                        guard.interest = Interest::READABLE;
                        self.io_reregister(reg, Interest::READABLE);
                    }
                }
                false => unregister = true,
            }
        }
        if unregister {
            self.io_unregister(fd);
        }
        existed
    }

    fn _sock_recv_native(&self, py: Python, fd: usize, sock: &Bound<PyAny>, fut: Py<PyAny>, n: usize) -> PyResult<()> {
        self.sock_op_add(py, fd, sock, PySockOp::Recv { fut, n }, false)
    }

    fn _sock_recv_into_native(
        &self,
        py: Python,
        fd: usize,
        sock: &Bound<PyAny>,
        fut: Py<PyAny>,
        buf: Py<PyAny>,
    ) -> PyResult<()> {
        self.sock_op_add(py, fd, sock, PySockOp::RecvInto { fut, buf }, false)
    }

    fn _sock_sendall_native(
        &self,
        py: Python,
        fd: usize,
        sock: &Bound<PyAny>,
        fut: Py<PyAny>,
        data: &Bound<PyAny>,
        sent: usize,
    ) -> PyResult<()> {
        let chunk = match data.cast::<pyo3::types::PyBytes>() {
            Ok(pybytes) => WriteChunk::py(pybytes, sent),
            _ => {
                let bytes = data.extract::<std::borrow::Cow<[u8]>>()?;
                WriteChunk::owned((&bytes[sent..]).into())
            }
        };
        self.sock_op_add(py, fd, sock, PySockOp::SendAll { fut, chunk }, true)
    }

    fn _sock_op_cancel(&self, fd: usize, write: bool) {
        let map = self.handles_fd.pin();
        let Some(reg) = map.get(&fd) else {
            return;
        };
        let IOHandle::PySock(handle) = &reg.handle else {
            return;
        };
        let mut guard = handle.lock().unwrap();
        let slot = match write {
            true => &mut guard.writer,
            false => &mut guard.reader,
        };
        _ = slot.take();
    }

    fn _tcp_conn(
        pyself: Py<Self>,
        py: Python,
        sock: (i32, i32),
        protocol_factory: Py<PyAny>,
    ) -> PyResult<(Py<TCPTransport>, Py<PyAny>)> {
        let rself = pyself.get();
        let transport = TCPTransport::from_py(py, &pyself, sock, protocol_factory);
        let fd = transport.fd;
        let pytransport = Py::new(py, transport)?;

        #[allow(clippy::cast_possible_wrap)]
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::TCPStream(pytransport.clone_ref(py)),
        });
        pytransport.borrow(py).io_attach(&reg);
        rself.tcp_transports.pin().insert(fd, pytransport.clone_ref(py));

        #[allow(clippy::cast_possible_wrap)]
        let mut source = Source::FD(fd as i32);
        _ = rself.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE);

        let proto = TCPTransport::attach(&pytransport, py)?;
        Ok((pytransport, proto))
    }

    #[pyo3(signature = (sock, protocol, config, sslcontext, server_hostname, waiter, handshake_timeout, shutdown_timeout))]
    fn _tls_conn(
        pyself: Py<Self>,
        py: Python,
        sock: &Bound<PyAny>,
        protocol: Py<PyAny>,
        config: Py<TLSConfig>,
        sslcontext: Py<PyAny>,
        server_hostname: Option<String>,
        waiter: Py<PyAny>,
        handshake_timeout: f64,
        shutdown_timeout: f64,
    ) -> PyResult<Py<TLSTCPTransport>> {
        if !handshake_timeout.is_finite() || handshake_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_handshake_timeout must be a positive finite number",
            ));
        }
        if !shutdown_timeout.is_finite() || shutdown_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_shutdown_timeout must be a positive finite number",
            ));
        }
        let handshake_duration = Duration::try_from_secs_f64(handshake_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS handshake timeout"))?;
        let shutdown_duration = Duration::try_from_secs_f64(shutdown_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS shutdown timeout"))?;
        let app = AppProtocol::resolve(py, protocol.clone_ref(py))?;
        let rself = pyself.get();
        let fd = sock.call_method0("fileno")?.extract::<i32>()?;
        let family = sock.getattr("family")?.extract::<i32>()?;
        if fd < 0 {
            return Err(pyo3::exceptions::PyOSError::new_err((
                libc::EBADF,
                "Bad file descriptor",
            )));
        }
        let conn = config.get().make_client_connection(server_hostname)?;
        rself.tls_fd_prepare(fd as usize)?;

        _ = sock.call_method0("detach")?;
        let socket = unsafe { socket2::Socket::from_raw_fd(fd) };
        socket.set_nonblocking(true)?;
        let std_stream: std::net::TcpStream = socket.into();
        let stream = TcpStream::from_std(std_stream);
        if family == libc::AF_INET || family == libc::AF_INET6 {
            _ = stream.set_nodelay(true);
        }
        let transport = TLSTCPTransport::new(
            py,
            &pyself,
            stream,
            family,
            app,
            conn,
            sslcontext,
            Some(waiter),
            None,
            shutdown_duration,
        );
        let pytransport = Py::new(py, transport)?;
        rself.tls_stream_register(&pytransport, py, handshake_duration, false, None)?;
        Ok(pytransport)
    }

    fn _tls_upgrade(
        pyself: Py<Self>,
        py: Python,
        transport: Py<PyAny>,
        protocol: Py<PyAny>,
        config: Py<TLSConfig>,
        sslcontext: Py<PyAny>,
        server_hostname: Option<String>,
        waiter: Py<PyAny>,
        handshake_timeout: f64,
        shutdown_timeout: f64,
        initial_input: Option<Py<PyAny>>,
    ) -> PyResult<Py<TLSTCPTransport>> {
        if !handshake_timeout.is_finite() || handshake_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_handshake_timeout must be a positive finite number",
            ));
        }
        if !shutdown_timeout.is_finite() || shutdown_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_shutdown_timeout must be a positive finite number",
            ));
        }
        let handshake_duration = Duration::try_from_secs_f64(handshake_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS handshake timeout"))?;
        let shutdown_duration = Duration::try_from_secs_f64(shutdown_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS shutdown timeout"))?;
        let old = transport
            .extract::<Py<TCPTransport>>(py)
            .map_err(|_| pyo3::exceptions::PyTypeError::new_err("start_tls requires a plain TCP transport"))?;
        let rself = pyself.get();
        let fd = old.borrow(py).fd;
        if rself.tls_transports.pin().contains_key(&fd) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "File descriptor is already used by a TLS transport",
            ));
        }
        if !old.borrow(py).upgrade_allowed() || !old.borrow(py).has_protocol(&protocol) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "TCP transport is not available for TLS upgrade",
            ));
        }
        let old_reg = old.borrow(py).io_reg();
        let current_reg = rself.handles_fd.pin().get(&fd).map(Arc::clone);
        let registration_matches = match (&old_reg, &current_reg) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        };
        if !registration_matches
            || rself
                .tcp_transports
                .pin()
                .get(&fd)
                .is_none_or(|current| current.as_ptr() != old.as_ptr())
        {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "TCP transport registration is stale",
            ));
        }
        let app = AppProtocol::resolve(py, protocol.clone_ref(py))?;
        let family = old.borrow(py).socket_family(py)?;
        let conn = config.get().make_connection(server_hostname)?;
        let placeholder = {
            let socket = socket2::Socket::new(socket2::Domain::from(family), socket2::Type::STREAM, None)?;
            socket.set_nonblocking(true)?;
            let std_stream: std::net::TcpStream = socket.into();
            TcpStream::from_std(std_stream)
        };
        let mut preread = VecDeque::new();
        if let Some(input) = initial_input {
            let bytes = input
                .bind(py)
                .cast_exact::<PyBytes>()
                .map_err(|_| pyo3::exceptions::PyTypeError::new_err("StreamReader buffer must be bytes"))?;
            if !bytes.as_bytes().is_empty() {
                preread.push_back(WriteChunk::py(bytes, 0));
            }
        }
        let sock = SocketWrapper::from_fd(py, fd, family, socket2::Type::STREAM, 0);
        let plain_lfd = old.borrow(py).lfd;
        let plain_listener = plain_lfd.and_then(|lfd| {
            rself
                .handles_fd
                .pin()
                .get(&lfd)
                .map(Arc::clone)
                .filter(|reg| matches!(&reg.handle, IOHandle::TCPListener(_)))
                .map(|reg| Arc::downgrade(&reg))
        });
        let pytransport = Py::new(
            py,
            TLSTCPTransport::new_upgraded(
                py,
                &pyself,
                fd,
                sock,
                app,
                conn,
                sslcontext,
                Some(waiter),
                shutdown_duration,
                64 * 1024,
                16 * 1024,
                false,
                plain_lfd,
                plain_listener.clone(),
                preread,
            ),
        )?;
        rself.tls_transports.pin().insert(fd, pytransport.clone_ref(py));
        let retired = match old.borrow(py).retire_for_tls(py, placeholder) {
            Ok(retired) => retired,
            Err(err) => {
                rself.tls_stream_close_unregistered(fd, &pytransport);
                return Err(err);
            }
        };
        pytransport.borrow(py).init_upgraded(
            retired.stream,
            retired.write_buf,
            retired.write_buf_dsize,
            retired.water_hi,
            retired.water_lo,
            retired.proto_paused,
        );
        if rself
            .tcp_transports
            .pin()
            .get(&fd)
            .is_some_and(|current| current.as_ptr() == old.as_ptr())
        {
            rself.tcp_transports.pin().remove(&fd);
        }
        let unregister_old = match (&old_reg, rself.handles_fd.pin().get(&fd)) {
            (Some(expected), Some(current)) => Arc::ptr_eq(expected, current),
            _ => false,
        };
        if unregister_old {
            rself.io_unregister(fd);
        }
        if let Some(lfd) = retired.lfd {
            if let Some(streams) = rself.tcp_lstreams.pin().get(&lfd) {
                streams.pin().remove(&fd);
            }
            if plain_listener.is_some() {
                rself.tls_upgraded_track(py, lfd, fd, &pytransport);
            }
        }
        if let Err(err) = old.borrow(py).set_successor(pytransport.clone_ref(py).into_any()) {
            TLSTCPTransport::finish(&pytransport, py, Some(err));
            return Ok(pytransport);
        }
        let handle = TLSTCPUpgradeHandle {
            transport: pytransport.clone_ref(py),
            handshake_timeout: handshake_duration,
        };
        if let Err(err) = rself.schedule_handle(handle, None) {
            let pyerr = PyErr::from(err);
            TLSTCPTransport::finish(&pytransport, py, Some(pyerr));
        }
        Ok(pytransport)
    }

    fn _tls_server(
        pyself: Py<Self>,
        py: Python,
        socks: Vec<Py<PyAny>>,
        protocol_factory: Py<PyAny>,
        backlog: i32,
        config: Py<TLSConfig>,
        sslcontext: Py<PyAny>,
        handshake_timeout: f64,
        shutdown_timeout: f64,
    ) -> PyResult<Py<TLSTCPServer>> {
        if !handshake_timeout.is_finite() || handshake_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_handshake_timeout must be a positive finite number",
            ));
        }
        if !shutdown_timeout.is_finite() || shutdown_timeout <= 0.0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "ssl_shutdown_timeout must be a positive finite number",
            ));
        }
        let handshake_duration = Duration::try_from_secs_f64(handshake_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS handshake timeout"))?;
        let shutdown_duration = Duration::try_from_secs_f64(shutdown_timeout)
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid TLS shutdown timeout"))?;
        let config = match &config.get().kind {
            TLSConfigKind::Server(config) => config.clone(),
            TLSConfigKind::Client { .. } => {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "a server TLS configuration is required",
                ));
            }
        };
        let rself = pyself.get();
        let mut rsocks = Vec::with_capacity(socks.len());
        for sock in &socks {
            let fd = sock.bind(py).call_method0("fileno")?.extract::<i32>()?;
            let family = sock.bind(py).getattr("family")?.extract::<i32>()?;
            if family != libc::AF_INET && family != libc::AF_INET6 {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "TLS listeners require an INET stream socket",
                ));
            }
            rself.tls_fd_prepare(fd as usize)?;
            rsocks.push((
                fd,
                family,
                sock.bind(py).getattr("type")?.extract::<i32>()?,
                sock.bind(py).getattr("proto")?.extract::<i32>()?,
            ));
        }
        let mut detached = Vec::with_capacity(socks.len());
        let detach_result = (|| -> PyResult<()> {
            for sock in &socks {
                let fd = sock.bind(py).call_method0("detach")?.extract::<i32>()?;
                detached.push(fd);
            }
            Ok(())
        })();
        if let Err(err) = detach_result {
            for fd in detached {
                unsafe {
                    libc::close(fd);
                }
            }
            return Err(err);
        }
        let server = TLSTCPServer::from_fds(
            py,
            &pyself,
            rsocks,
            protocol_factory,
            backlog,
            config,
            sslcontext,
            handshake_duration,
            shutdown_duration,
        )?;
        let server = Py::new(py, server)?;
        for (fd, queued) in server.borrow(py).listener_reservations() {
            let registration = match rself.tls_listener_reserve(&server, py, fd, queued) {
                Ok(registration) => registration,
                Err(err) => {
                    TLSTCPServer::close_server(server.clone_ref(py), py);
                    return Err(err);
                }
            };
            server
                .borrow(py)
                .set_listener_registration(fd, Arc::downgrade(&registration));
        }
        Ok(server)
    }

    fn _tcp_server(
        pyself: Py<Self>,
        py: Python,
        rsocks: Vec<(i32, i32, i32, i32)>,
        protocol_factory: Py<PyAny>,
        backlog: i32,
    ) -> PyResult<Py<Server>> {
        let closed = Arc::new(atomic::AtomicBool::new(false));
        let mut servers = Vec::with_capacity(rsocks.len());
        let mut psocks = Vec::with_capacity(rsocks.len());
        for (fd, family, stype, proto) in rsocks {
            servers.push(TCPServer::from_fd(fd, family, backlog, protocol_factory.clone_ref(py)));
            psocks.push(Py::new(
                py,
                PseudoSocket::new(fd, family, stype, proto, closed.clone()),
            )?);
        }
        let server = Server::tcp(pyself.clone_ref(py), psocks, servers, closed);
        Py::new(py, server)
    }

    fn _tcp_stream_bound(&self, fd: usize) -> bool {
        self.tcp_transports.pin().contains_key(&fd) || self.tls_transports.pin().contains_key(&fd)
    }

    fn _udp_conn(
        pyself: Py<Self>,
        py: Python,
        sock: (i32, i32),
        protocol_factory: Py<PyAny>,
        remote_addr: Option<(String, u16)>,
    ) -> PyResult<(Py<UDPTransport>, Py<PyAny>)> {
        let rself = pyself.get();
        let transport = UDPTransport::from_py(py, &pyself, sock, protocol_factory, remote_addr);
        let fd = transport.fd;
        let pytransport = Py::new(py, transport)?;

        #[allow(clippy::cast_possible_wrap)]
        let reg = Arc::new(IORegistration {
            sched: ScheduledIO::new(fd as i32, true, false),
            handle: IOHandle::UDPSocket(pytransport.clone_ref(py)),
        });
        pytransport.borrow(py).io_attach(&reg);
        rself.udp_transports.pin().insert(fd, pytransport.clone_ref(py));

        #[allow(clippy::cast_possible_wrap)]
        let mut source = Source::FD(fd as i32);
        _ = rself.io_register(&reg, &mut source, Interest::READABLE | Interest::WRITABLE);

        let proto = UDPTransport::attach(&pytransport, py)?;
        Ok((pytransport, proto))
    }

    fn _sig_add(&self, py: Python, sig: u8, callback: Py<PyAny>, args: Py<PyAny>, context: Py<PyAny>) {
        let handle = Py::new(py, CBHandle::new(callback, args, context)).unwrap();
        self.sig_handlers.pin().insert(sig, handle);
    }

    fn _sig_rem(&self, sig: u8) -> bool {
        self.sig_handlers.pin().remove(&sig).is_some()
    }

    fn _sig_clear(&self) {
        self.sig_handlers.pin().clear();
    }

    fn _run(&self, py: Python) -> PyResult<()> {
        let mut state = EventLoopRunState {
            buf: vec![0; 4096].into_boxed_slice(),
            events: event::Events::with_capacity(128),
            read_buf: vec![0; 262_144].into_boxed_slice(),
            iovecs: Vec::with_capacity(64),
            ready: VecDeque::with_capacity(128),
            tick_last: 0,
        };

        loop {
            if self.stopping.load(atomic::Ordering::Acquire) {
                break;
            }
            if let Err(err) = self.step(py, &mut state) {
                if err.kind() == std::io::ErrorKind::Interrupted {
                    if self.sig_loop_handled.swap(false, atomic::Ordering::Relaxed) {
                        continue;
                    }
                    py.check_signals()?;
                    continue;
                }
                return Err(err.into());
            }
        }

        Ok(())
    }
}

pub(crate) fn init_pymodule(module: &Bound<PyModule>) -> PyResult<()> {
    module.add_class::<EventLoop>()?;

    Ok(())
}
