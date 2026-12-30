use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    io::{BufRead, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    rc::Rc,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use mio::net::TcpStream;
use pyo3::{
    buffer::{PyBuffer, PyUntypedBuffer},
    exceptions::{PyConnectionAbortedError, PyConnectionResetError, PyNotImplementedError, PyTimeoutError},
    prelude::*,
    types::{PyBytes, PySlice},
};
use rustls::{Connection, ServerConfig, ServerConnection};

use crate::{
    event_loop::{EventLoop, EventLoopRunState, IORegistration},
    handles::Handle,
    log::LogExc,
    py::{fut_done, fut_set_pyerr, fut_set_result},
    sock::{PseudoSocket, SocketWrapper},
    utils::WriteChunk,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TLSPhase {
    Handshaking,
    Established,
    Closing,
    Shutdown,
    Failing,
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimeoutKind {
    Handshake,
    Shutdown,
}

#[derive(Clone, Copy)]
enum FlowAction {
    Pause,
    Resume,
}

enum DrainAction {
    Retry,
    Stop,
    Continue,
}

enum Plaintext {
    Copied(Rc<AppProtocol>, Vec<u8>),
    Buffered(Rc<AppProtocol>, u64, usize),
}

const TLS_FEED_MAX: usize = 16 * 1024;
const TLS_OUTPUT_BUFFER_SIZE: usize = TLS_FEED_MAX + 1024;
const TLS_READ_BUDGET: usize = 256 * 1024;
const TLS_READ_MAX_ITERATIONS: usize = 64;

pub(crate) struct AppProtocol {
    proto: Py<PyAny>,
    connection_made: Py<PyAny>,
    connection_lost: Py<PyAny>,
    eof_received: Option<Py<PyAny>>,
    sink: ReadSink,
}

enum ReadSink {
    Copied(Py<PyAny>),
    Buffered {
        get_buffer: Py<PyAny>,
        buffer_updated: Py<PyAny>,
    },
}

impl AppProtocol {
    pub(crate) fn resolve(py: Python, proto: Py<PyAny>) -> PyResult<Rc<Self>> {
        let connection_made = proto.bind(py).getattr("connection_made")?.unbind();
        let connection_lost = proto.bind(py).getattr("connection_lost")?.unbind();
        let eof_received = optional_attr(proto.bind(py), "eof_received")?.map(pyo3::Bound::unbind);
        let buffered = proto.bind(py).is_instance(crate::py::asyncio_proto_buf(py)?)?;
        let sink = if buffered {
            ReadSink::Buffered {
                get_buffer: proto.bind(py).getattr("get_buffer")?.unbind(),
                buffer_updated: proto.bind(py).getattr("buffer_updated")?.unbind(),
            }
        } else {
            ReadSink::Copied(proto.bind(py).getattr("data_received")?.unbind())
        };
        Ok(Rc::new(Self {
            proto,
            connection_made,
            connection_lost,
            eof_received,
            sink,
        }))
    }

    fn same_methods(&self, other: &Self, py: Python) -> PyResult<bool> {
        Ok(self.proto.as_ptr() == other.proto.as_ptr()
            && method_eq(py, &self.connection_made, &other.connection_made)?
            && method_eq(py, &self.connection_lost, &other.connection_lost)?
            && match (&self.eof_received, &other.eof_received) {
                (Some(left), Some(right)) => method_eq(py, left, right)?,
                (None, None) => true,
                _ => false,
            }
            && match (&self.sink, &other.sink) {
                (ReadSink::Copied(left), ReadSink::Copied(right)) => method_eq(py, left, right)?,
                (
                    ReadSink::Buffered {
                        get_buffer: left_get,
                        buffer_updated: left_updated,
                    },
                    ReadSink::Buffered {
                        get_buffer: right_get,
                        buffer_updated: right_updated,
                    },
                ) => method_eq(py, left_get, right_get)? && method_eq(py, left_updated, right_updated)?,
                _ => false,
            })
    }
}

fn optional_attr<'py>(obj: &Bound<'py, PyAny>, name: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
    match obj.getattr(name) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.is_instance_of::<pyo3::exceptions::PyAttributeError>(obj.py()) => Ok(None),
        Err(err) => Err(err),
    }
}

fn method_eq(py: Python, left: &Py<PyAny>, right: &Py<PyAny>) -> PyResult<bool> {
    let left = left.bind(py);
    let right = right.bind(py);
    let left_self = optional_attr(left, "__self__")?;
    let right_self = optional_attr(right, "__self__")?;
    let left_func = optional_attr(left, "__func__")?;
    let right_func = optional_attr(right, "__func__")?;
    if let (Some(left_self), Some(right_self), Some(left_func), Some(right_func)) =
        (left_self, right_self, left_func, right_func)
    {
        return Ok(left_self.as_ptr() == right_self.as_ptr() && left_func.as_ptr() == right_func.as_ptr());
    }
    left.eq(right)
}

#[allow(clippy::struct_excessive_bools)]
struct TLSTCPState {
    stream: Option<TcpStream>,
    conn: Connection,
    phase: TLSPhase,
    waiter: Option<Py<PyAny>>,
    server: Option<Py<TLSTCPServer>>,
    app_connected: bool,
    skip_connection_made: bool,
    plain_lfd: Option<usize>,
    plain_listener: Option<Weak<IORegistration>>,
    preread: VecDeque<WriteChunk>,
    conn_lost: bool,
    timer: Option<Arc<AtomicBool>>,
    out: VecDeque<WriteChunk>,
    out_dsize: usize,
    pending: VecDeque<WriteChunk>,
    pending_size: usize,
    water_hi: usize,
    water_lo: usize,
    write_paused: bool,
    read_paused: bool,
    write_error: Option<PyErr>,
    app: Rc<AppProtocol>,
    protocol_generation: u64,
    peer_closed: bool,
    eof_delivered: bool,
    close_notify_queued: bool,
    raw_fin: bool,
    shutdown_timeout: Duration,
    read_resume_pending: bool,
}

#[pyclass(frozen, unsendable, module = "rloop._rloop")]
pub(crate) struct TLSTCPTransport {
    pub fd: usize,
    io: std::sync::OnceLock<Weak<IORegistration>>,
    state: RefCell<TLSTCPState>,
    pyloop: Py<EventLoop>,
    sock: Py<SocketWrapper>,
    sslcontext: Py<PyAny>,
}

struct TLSTransportParts {
    fd: usize,
    stream: Option<TcpStream>,
    sock: Py<SocketWrapper>,
    app_connected: bool,
    skip_connection_made: bool,
    plain_lfd: Option<usize>,
    plain_listener: Option<Weak<IORegistration>>,
    preread: VecDeque<WriteChunk>,
    water_hi: usize,
    water_lo: usize,
    write_paused: bool,
}

impl TLSTCPTransport {
    pub(crate) fn new(
        py: Python,
        pyloop: &Py<EventLoop>,
        stream: TcpStream,
        family: i32,
        app: Rc<AppProtocol>,
        conn: Connection,
        sslcontext: Py<PyAny>,
        waiter: Option<Py<PyAny>>,
        server: Option<Py<TLSTCPServer>>,
        shutdown_timeout: Duration,
    ) -> Self {
        let fd = stream.as_raw_fd() as usize;
        let sock = SocketWrapper::from_fd(py, fd, family, socket2::Type::STREAM, 0);
        Self::new_with_parts(
            py,
            pyloop,
            app,
            conn,
            sslcontext,
            waiter,
            server,
            shutdown_timeout,
            TLSTransportParts {
                fd,
                stream: Some(stream),
                sock,
                app_connected: false,
                skip_connection_made: false,
                plain_lfd: None,
                plain_listener: None,
                preread: VecDeque::new(),
                water_hi: 64 * 1024,
                water_lo: 16 * 1024,
                write_paused: false,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_upgraded(
        py: Python,
        pyloop: &Py<EventLoop>,
        fd: usize,
        sock: Py<SocketWrapper>,
        app: Rc<AppProtocol>,
        conn: Connection,
        sslcontext: Py<PyAny>,
        waiter: Option<Py<PyAny>>,
        shutdown_timeout: Duration,
        water_hi: usize,
        water_lo: usize,
        write_paused: bool,
        plain_lfd: Option<usize>,
        plain_listener: Option<Weak<IORegistration>>,
        preread: VecDeque<WriteChunk>,
    ) -> Self {
        Self::new_with_parts(
            py,
            pyloop,
            app,
            conn,
            sslcontext,
            waiter,
            None,
            shutdown_timeout,
            TLSTransportParts {
                fd,
                stream: None,
                sock,
                app_connected: true,
                skip_connection_made: true,
                plain_lfd,
                plain_listener,
                preread,
                water_hi,
                water_lo,
                write_paused,
            },
        )
    }

    fn new_with_parts(
        py: Python,
        pyloop: &Py<EventLoop>,
        app: Rc<AppProtocol>,
        conn: Connection,
        sslcontext: Py<PyAny>,
        waiter: Option<Py<PyAny>>,
        server: Option<Py<TLSTCPServer>>,
        shutdown_timeout: Duration,
        parts: TLSTransportParts,
    ) -> Self {
        Self {
            fd: parts.fd,
            io: std::sync::OnceLock::new(),
            state: RefCell::new(TLSTCPState {
                stream: parts.stream,
                conn,
                phase: TLSPhase::Handshaking,
                waiter,
                server,
                app_connected: parts.app_connected,
                skip_connection_made: parts.skip_connection_made,
                plain_lfd: parts.plain_lfd,
                plain_listener: parts.plain_listener,
                preread: parts.preread,
                conn_lost: false,
                timer: None,
                out: VecDeque::new(),
                out_dsize: 0,
                pending: VecDeque::new(),
                pending_size: 0,
                water_hi: parts.water_hi,
                water_lo: parts.water_lo,
                write_paused: parts.write_paused,
                read_paused: false,
                write_error: None,
                app,
                protocol_generation: 0,
                peer_closed: false,
                eof_delivered: false,
                close_notify_queued: false,
                raw_fin: false,
                shutdown_timeout,
                read_resume_pending: false,
            }),
            pyloop: pyloop.clone_ref(py),
            sock: parts.sock,
            sslcontext,
        }
    }

    pub(crate) fn init_upgraded(
        &self,
        stream: TcpStream,
        out: VecDeque<WriteChunk>,
        out_dsize: usize,
        water_hi: usize,
        water_lo: usize,
        write_paused: bool,
    ) {
        let mut state = self.state.borrow_mut();
        state.stream = Some(stream);
        state.out = out;
        state.out_dsize = out_dsize;
        state.water_hi = water_hi;
        state.water_lo = water_lo;
        state.write_paused = write_paused;
    }

    pub(crate) fn io_attach(&self, reg: &Arc<IORegistration>) {
        _ = self.io.set(Arc::downgrade(reg));
    }

    pub(crate) fn io_reg(&self) -> Option<Arc<IORegistration>> {
        self.io.get().and_then(Weak::upgrade)
    }

    pub(crate) fn is_handshaking(&self) -> bool {
        self.state.borrow().phase == TLSPhase::Handshaking
    }

    pub(crate) fn plain_lfd(&self) -> Option<usize> {
        self.state.borrow().plain_lfd
    }

    pub(crate) fn plain_listener_matches(&self, listener: &Arc<IORegistration>) -> bool {
        self.state
            .borrow()
            .plain_listener
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|reg| Arc::ptr_eq(&reg, listener))
    }

    pub(crate) fn set_handshake_timer(&self, flag: Arc<AtomicBool>) {
        self.state.borrow_mut().timer = Some(flag);
    }

    pub(crate) fn claim_read_handle(&self) -> bool {
        let mut state = self.state.borrow_mut();
        if state.read_resume_pending {
            false
        } else {
            state.read_resume_pending = true;
            true
        }
    }

    fn schedule_read_continuation(pyself: &Py<Self>, py: Python) -> PyResult<()> {
        let pyloop = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.read_resume_pending || matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                return Ok(());
            }
            state.read_resume_pending = true;
            transport.pyloop.clone_ref(py)
        };
        if let Err(err) = pyloop.get().schedule_handle(
            TLSTCPReadHandle {
                transport: pyself.clone_ref(py),
            },
            None,
        ) {
            let pyerr = PyErr::from(err);
            pyself.borrow(py).state.borrow_mut().read_resume_pending = false;
            Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        matches!(self.state.borrow().phase, TLSPhase::Failing | TLSPhase::Closed)
    }

    fn drain_rustls(state: &mut TLSTCPState) -> std::io::Result<bool> {
        if !state.conn.wants_write() {
            return Ok(false);
        }
        let mut buffer = vec![0u8; TLS_OUTPUT_BUFFER_SIZE].into_boxed_slice();
        let mut progress = false;
        while state.conn.wants_write() {
            let mut writer = &mut buffer[..];
            let written = state.conn.write_tls(&mut writer)?;
            if written == 0 {
                break;
            }
            state.out_dsize += written;
            state
                .out
                .push_back(WriteChunk::owned(buffer[..written].to_vec().into_boxed_slice()));
            progress = true;
        }
        Ok(progress)
    }

    fn send_out(transport: &Self, state: &mut TLSTCPState) -> std::io::Result<(bool, bool)> {
        let mut progress = false;
        loop {
            let result = {
                let Some(chunk) = state.out.front_mut() else {
                    break;
                };
                let Some(stream) = state.stream.as_mut() else {
                    return Ok((false, progress));
                };
                stream.write(chunk.as_slice())
            };
            match result {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write TLS output",
                    ));
                }
                Ok(written) => {
                    let chunk = state.out.front_mut().unwrap();
                    chunk.off += written;
                    state.out_dsize -= written;
                    if chunk.remaining() == 0 {
                        state.out.pop_front();
                    }
                    progress = true;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(reg) = transport.io_reg() {
                        reg.sched.arm_w();
                        reg.sched.clear_ready_w();
                    }
                    return Ok((true, progress));
                }
                Err(err) => return Err(err),
            }
        }
        Ok((false, progress))
    }

    fn feed_plaintext(state: &mut TLSTCPState) -> std::io::Result<bool> {
        if !matches!(state.phase, TLSPhase::Established | TLSPhase::Closing)
            || !state.out.is_empty()
            || state.pending.is_empty()
        {
            return Ok(false);
        }
        let mut budget = TLS_FEED_MAX;
        let mut progress = false;
        while budget > 0 && !state.pending.is_empty() {
            let result = {
                let TLSTCPState { pending, conn, .. } = &mut *state;
                let chunk = pending.front_mut().unwrap();
                let limit = budget.min(chunk.remaining());
                conn.writer().write(&chunk.as_slice()[..limit])
            };
            match result {
                Ok(0) => break,
                Ok(written) => {
                    let chunk = state.pending.front_mut().unwrap();
                    chunk.off += written;
                    state.pending_size -= written;
                    budget -= written;
                    progress = true;
                    if chunk.remaining() == 0 {
                        state.pending.pop_front();
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        Ok(progress)
    }

    fn flush_state(transport: &Self, state: &mut TLSTCPState, allow_plaintext: bool) -> std::io::Result<()> {
        if state.phase == TLSPhase::Failing {
            return Ok(());
        }
        loop {
            let mut progress = Self::drain_rustls(state)?;
            let (blocked, made_progress) = Self::send_out(transport, state)?;
            progress |= made_progress;
            if blocked {
                return Ok(());
            }
            if allow_plaintext {
                progress |= Self::feed_plaintext(state)?;
            }
            progress |= Self::drain_rustls(state)?;
            let (blocked, made_progress) = Self::send_out(transport, state)?;
            progress |= made_progress;
            if blocked {
                return Ok(());
            }

            if state.phase == TLSPhase::Closing && state.pending.is_empty() {
                if !state.raw_fin && !state.close_notify_queued {
                    state.conn.send_close_notify();
                    state.close_notify_queued = true;
                    progress = true;
                }
                state.phase = TLSPhase::Shutdown;
            }

            let work_remaining = !state.out.is_empty()
                || state.conn.wants_write()
                || (matches!(state.phase, TLSPhase::Established | TLSPhase::Closing) && !state.pending.is_empty());
            if !progress || !work_remaining {
                if let Some(reg) = transport.io_reg() {
                    if work_remaining {
                        reg.sched.arm_w();
                        reg.sched.clear_ready_w();
                    } else {
                        reg.sched.disarm_w();
                    }
                }
                return Ok(());
            }
        }
    }

    fn flow_edge(pyself: &Py<Self>, py: Python) {
        let action = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if !state.app_connected || state.conn_lost || matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                return;
            }
            let size = state.pending_size + state.out_dsize;
            if size > state.water_hi && !state.write_paused && state.phase == TLSPhase::Established {
                state.write_paused = true;
                Some(FlowAction::Pause)
            } else if size <= state.water_lo && state.write_paused {
                state.write_paused = false;
                Some(FlowAction::Resume)
            } else {
                None
            }
        };
        let Some(action) = action else {
            return;
        };
        let (pyloop, proto, method) = {
            let transport = pyself.borrow(py);
            let method = match action {
                FlowAction::Pause => "pause_writing",
                FlowAction::Resume => "resume_writing",
            };
            (
                transport.pyloop.clone_ref(py),
                transport.state.borrow().app.proto.clone_ref(py),
                method,
            )
        };
        let result = match action {
            FlowAction::Pause => proto.call_method0(py, "pause_writing"),
            FlowAction::Resume => proto.call_method0(py, "resume_writing"),
        };
        if let Err(err) = result {
            let ctx = LogExc::transport(
                err,
                format!("protocol.{method}() failed"),
                proto,
                pyself.clone_ref(py).into_any(),
            );
            _ = pyloop.get().log_exception(py, ctx);
        }
    }

    fn flush_deferred(pyself: &Py<Self>, py: Python) {
        let result = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                return;
            }
            Self::flush_state(&transport, &mut state, true)
        };
        if let Err(err) = result {
            let pyerr = PyErr::from(err);
            let schedule = {
                let transport = pyself.borrow(py);
                let mut state = transport.state.borrow_mut();
                if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                    false
                } else {
                    if state.write_error.is_none() {
                        state.write_error = Some(pyerr.clone_ref(py));
                    }
                    state.phase = TLSPhase::Failing;
                    true
                }
            };
            if schedule {
                let pyloop = pyself.borrow(py).pyloop.clone_ref(py);
                if let Err(err) = pyloop.get().schedule_handle(
                    TLSTCPWriteHandle {
                        transport: pyself.clone_ref(py),
                    },
                    None,
                ) {
                    Self::finish(pyself, py, Some(PyErr::from(err)));
                }
            }
            return;
        }
        Self::flow_edge(pyself, py);
    }

    fn flush(pyself: &Py<Self>, py: Python) -> PyResult<()> {
        let result = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                return Ok(());
            }
            Self::flush_state(&transport, &mut state, true)
        };
        if let Err(err) = result {
            let pyerr = PyErr::from(err);
            Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        Self::flow_edge(pyself, py);
        Ok(())
    }

    fn maybe_handshake_complete(pyself: &Py<Self>, py: Python) {
        let action = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.phase != TLSPhase::Handshaking || state.conn.is_handshaking() {
                None
            } else {
                state.phase = TLSPhase::Established;
                state.app_connected = true;
                if let Some(flag) = state.timer.take() {
                    flag.store(true, Ordering::Relaxed);
                }
                Some((
                    state.waiter.take(),
                    state.app.connection_made.clone_ref(py),
                    state.skip_connection_made,
                ))
            }
        };
        let Some((waiter, conn_made, skip_connection_made)) = action else {
            return;
        };
        if skip_connection_made {
            if let Some(waiter) = waiter
                && !fut_done(py, &waiter)
            {
                fut_set_result(py, &waiter, py.None());
            }
            return;
        }
        let has_waiter = waiter.is_some();

        match conn_made.call1(py, (pyself.clone_ref(py),)) {
            Ok(_) => {
                if let Some(waiter) = waiter
                    && !fut_done(py, &waiter)
                {
                    fut_set_result(py, &waiter, py.None());
                }
            }
            Err(err) => {
                let waiter_done = waiter.as_ref().is_some_and(|waiter| fut_done(py, waiter));
                if !has_waiter || waiter_done {
                    let (pyloop, proto) = {
                        let transport = pyself.borrow(py);
                        (
                            transport.pyloop.clone_ref(py),
                            transport.state.borrow().app.proto.clone_ref(py),
                        )
                    };
                    let ctx = LogExc::transport(
                        err.clone_ref(py),
                        "protocol.connection_made() failed".into(),
                        proto,
                        pyself.clone_ref(py).into_any(),
                    );
                    _ = pyloop.get().log_exception(py, ctx);
                }
                if let Some(waiter) = waiter
                    && !fut_done(py, &waiter)
                {
                    fut_set_pyerr(py, &waiter, err.clone_ref(py));
                }
                Self::finish(pyself, py, Some(err));
            }
        }
    }

    fn drain_plaintext(pyself: &Py<Self>, py: Python) -> PyResult<DrainAction> {
        let mut retries = 0;
        loop {
            let snapshot = {
                let transport = pyself.borrow(py);
                let mut state = transport.state.borrow_mut();
                if state.phase != TLSPhase::Established || state.read_paused {
                    return Ok(DrainAction::Stop);
                }
                let app = state.app.clone();
                match &app.sink {
                    ReadSink::Copied(_) => {
                        let mut buffer = [0u8; 16 * 1024];
                        match state.conn.reader().read(&mut buffer) {
                            Ok(0) => return Ok(DrainAction::Continue),
                            Ok(read) => Some(Plaintext::Copied(app, buffer[..read].to_vec())),
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                return Ok(DrainAction::Continue);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                                return Ok(DrainAction::Continue);
                            }
                            Err(err) => {
                                let pyerr = PyErr::from(err);
                                drop(state);
                                drop(transport);
                                Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                                return Err(pyerr);
                            }
                        }
                    }
                    ReadSink::Buffered { .. } => {
                        let generation = state.protocol_generation;
                        match state.conn.reader().fill_buf() {
                            Ok([]) => return Ok(DrainAction::Continue),
                            Ok(data) => Some(Plaintext::Buffered(app, generation, data.len())),
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                return Ok(DrainAction::Continue);
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                                return Ok(DrainAction::Continue);
                            }
                            Err(err) => {
                                let pyerr = PyErr::from(err);
                                drop(state);
                                drop(transport);
                                Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                                return Err(pyerr);
                            }
                        }
                    }
                }
            };
            let Some(snapshot) = snapshot else {
                return Ok(DrainAction::Continue);
            };
            match snapshot {
                Plaintext::Copied(app, data) => {
                    let callback = match &app.sink {
                        ReadSink::Copied(callback) => callback.clone_ref(py),
                        ReadSink::Buffered { .. } => unreachable!(),
                    };
                    if let Err(err) = callback.call1(py, (PyBytes::new(py, &data),)) {
                        return Err(Self::fail_callback(pyself, py, &app, "data_received", err));
                    }
                }
                Plaintext::Buffered(app, generation, chunk_len) => {
                    match Self::deliver_buffered(pyself, py, app, generation, chunk_len)? {
                        DrainAction::Retry => {
                            retries += 1;
                            if retries >= 16 {
                                Self::schedule_read_continuation(pyself, py)?;
                                return Ok(DrainAction::Retry);
                            }
                        }
                        DrainAction::Stop => return Ok(DrainAction::Stop),
                        DrainAction::Continue => retries = 0,
                    }
                }
            }
        }
    }

    fn buffered_valid(pyself: &Py<Self>, py: Python, app: &Rc<AppProtocol>, generation: u64) -> bool {
        let transport = pyself.borrow(py);
        let state = transport.state.borrow();
        state.phase == TLSPhase::Established
            && !state.read_paused
            && state.protocol_generation == generation
            && Rc::ptr_eq(&state.app, app)
    }

    fn buffered_retry(pyself: &Py<Self>, py: Python) -> DrainAction {
        let transport = pyself.borrow(py);
        let state = transport.state.borrow();
        if state.read_paused || matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
            DrainAction::Stop
        } else {
            DrainAction::Retry
        }
    }

    fn deliver_buffered(
        pyself: &Py<Self>,
        py: Python,
        app: Rc<AppProtocol>,
        generation: u64,
        chunk_len: usize,
    ) -> PyResult<DrainAction> {
        let get_buffer = match &app.sink {
            ReadSink::Buffered { get_buffer, .. } => get_buffer.clone_ref(py),
            ReadSink::Copied(_) => unreachable!(),
        };
        let obj = match get_buffer.call1(py, (chunk_len,)) {
            Ok(obj) => obj.into_bound(py),
            Err(err) => return Err(Self::fail_callback(pyself, py, &app, "get_buffer", err)),
        };
        if !Self::buffered_valid(pyself, py, &app, generation) {
            drop(obj);
            return Ok(Self::buffered_retry(pyself, py));
        }
        let Ok(original) = PyUntypedBuffer::get(&obj) else {
            let err = pyo3::exceptions::PyTypeError::new_err("get_buffer() must return a writable C-contiguous buffer");
            drop(obj);
            return Err(Self::fail_callback(pyself, py, &app, "get_buffer", err));
        };
        if original.readonly() || !original.is_c_contiguous() || original.len_bytes() == 0 {
            let err = if original.len_bytes() == 0 {
                pyo3::exceptions::PyRuntimeError::new_err("get_buffer() returned an empty buffer")
            } else {
                pyo3::exceptions::PyTypeError::new_err("get_buffer() must return a writable C-contiguous buffer")
            };
            original.release(py);
            drop(obj);
            return Err(Self::fail_callback(pyself, py, &app, "get_buffer", err));
        }
        let count = chunk_len.min(original.len_bytes());
        let prepared = (|| {
            let builtins = py.import("builtins")?;
            let base = builtins.getattr("memoryview")?.call1((&obj,))?;
            let cast = base.call_method1("cast", ("B",))?;
            let slice = PySlice::new(py, 0, count.cast_signed(), 1);
            let view = cast.call_method1("__getitem__", (slice,))?;
            let buffer = PyBuffer::<u8>::get(&view)?;
            Ok((base, cast, view, buffer))
        })();
        let (base, cast, view, buffer) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                original.release(py);
                drop(obj);
                return Err(Self::fail_callback(pyself, py, &app, "get_buffer", err));
            }
        };
        let count = buffer.len_bytes();
        let copy_result = (|| -> PyResult<Option<()>> {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.phase != TLSPhase::Established
                || state.read_paused
                || state.protocol_generation != generation
                || !Rc::ptr_eq(&state.app, &app)
            {
                return Ok(None);
            }
            let mut reader = state.conn.reader();
            let available = reader.fill_buf().map_err(PyErr::from)?;
            if available.len() < count {
                return Ok(None);
            }
            buffer.copy_from_slice(py, &available[..count])?;
            Ok(Some(()))
        })();
        drop(buffer);
        drop(view);
        drop(cast);
        drop(base);
        original.release(py);
        drop(obj);
        match copy_result {
            Ok(Some(())) => {}
            Ok(None) => {
                return Ok(Self::buffered_retry(pyself, py));
            }
            Err(err) => return Err(Self::fail_callback(pyself, py, &app, "get_buffer", err)),
        }

        let committed = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.phase != TLSPhase::Established
                || state.read_paused
                || state.protocol_generation != generation
                || !Rc::ptr_eq(&state.app, &app)
            {
                false
            } else {
                state.conn.reader().consume(count);
                true
            }
        };
        if !committed {
            return Ok(Self::buffered_retry(pyself, py));
        }
        let buffer_updated = match &app.sink {
            ReadSink::Buffered { buffer_updated, .. } => buffer_updated.clone_ref(py),
            ReadSink::Copied(_) => unreachable!(),
        };
        if let Err(err) = buffer_updated.call1(py, (count,)) {
            return Err(Self::fail_callback(pyself, py, &app, "buffer_updated", err));
        }
        Ok(DrainAction::Continue)
    }

    fn fail_callback(pyself: &Py<Self>, py: Python, app: &AppProtocol, method: &str, err: PyErr) -> PyErr {
        Self::report_callback_error_with_app(pyself, py, app, method, err.clone_ref(py));
        Self::finish(pyself, py, Some(err.clone_ref(py)));
        err
    }

    fn report_callback_error_with_app(pyself: &Py<Self>, py: Python, app: &AppProtocol, method: &str, err: PyErr) {
        let pyloop = pyself.borrow(py).pyloop.clone_ref(py);
        let ctx = LogExc::transport(
            err,
            format!("protocol.{method}() failed"),
            app.proto.clone_ref(py),
            pyself.clone_ref(py).into_any(),
        );
        _ = pyloop.get().log_exception(py, ctx);
    }

    fn begin_shutdown(pyself: &Py<Self>, py: Python, raw_fin: bool) -> PyResult<()> {
        let phase = pyself.borrow(py).state.borrow().phase;
        if phase == TLSPhase::Handshaking {
            Self::finish(pyself, py, None);
            return Ok(());
        }
        if matches!(
            phase,
            TLSPhase::Closing | TLSPhase::Shutdown | TLSPhase::Failing | TLSPhase::Closed
        ) {
            return Ok(());
        }
        let (pyloop, reg, timeout, flag) = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            state.phase = TLSPhase::Closing;
            state.raw_fin = raw_fin;
            let flag = if state.timer.is_some() {
                None
            } else {
                let flag = Arc::new(AtomicBool::new(false));
                state.timer = Some(flag.clone());
                Some(flag)
            };
            (
                transport.pyloop.clone_ref(py),
                transport.io_reg(),
                state.shutdown_timeout,
                flag,
            )
        };
        if let Some(reg) = &reg {
            reg.sched.arm_r();
        }
        if let Some(flag) = flag {
            let duration = timeout;
            let registration = reg.as_ref().map_or_else(Weak::new, Arc::downgrade);
            let handle = TLSTCPTimeoutHandle {
                kind: TimeoutKind::Shutdown,
                fd: pyself.borrow(py).fd,
                registration,
                flag,
                timeout,
            };
            if let Err(err) = pyloop.get().schedule_handle(handle, Some(duration)) {
                let pyerr = PyErr::from(err);
                Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                return Err(pyerr);
            }
        }
        Self::schedule_read_continuation(pyself, py)?;
        if let Err(err) = pyloop.get().schedule_handle(
            TLSTCPWriteHandle {
                transport: pyself.clone_ref(py),
            },
            None,
        ) {
            let pyerr = PyErr::from(err);
            Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
            return Err(pyerr);
        }
        Ok(())
    }

    fn detect_raw_fin(pyself: &Py<Self>, py: Python, raw_fin: bool) -> PyResult<Option<bool>> {
        let transport = pyself.borrow(py);
        let mut state = transport.state.borrow_mut();
        match state.conn.process_new_packets() {
            Ok(io_state) if io_state.peer_has_closed() => Ok(Some(false)),
            Ok(_) => match state.conn.reader().fill_buf() {
                Ok([]) => Ok(Some(false)),
                Ok(_) => Ok(None),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(Some(raw_fin)),
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(Some(true)),
                Err(err) => {
                    let pyerr = PyErr::from(err);
                    drop(state);
                    drop(transport);
                    Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                    Err(pyerr)
                }
            },
            Err(err) => {
                let verification = matches!(err, rustls::Error::InvalidCertificate(_));
                let pyerr = Self::ssl_error(py, err.to_string(), verification);
                drop(state);
                drop(transport);
                Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                Err(pyerr)
            }
        }
    }

    fn handle_eof(pyself: &Py<Self>, py: Python, raw_fin: bool) -> PyResult<()> {
        let phase = pyself.borrow(py).state.borrow().phase;
        if matches!(phase, TLSPhase::Failing | TLSPhase::Closed) {
            return Ok(());
        }
        if phase == TLSPhase::Handshaking {
            Self::finish(
                pyself,
                py,
                Some(PyConnectionResetError::new_err("TLS EOF during handshake")),
            );
            return Ok(());
        }
        if matches!(phase, TLSPhase::Closing | TLSPhase::Shutdown) {
            pyself.borrow(py).state.borrow_mut().peer_closed = true;
            Self::discard_plaintext(pyself, py)?;
            let Some(detected_raw_fin) = Self::detect_raw_fin(pyself, py, raw_fin)? else {
                Self::schedule_read_continuation(pyself, py)?;
                return Ok(());
            };
            pyself.borrow(py).state.borrow_mut().raw_fin = detected_raw_fin;
            Self::deliver_eof(pyself, py)?;
            let _ = Self::flush(pyself, py);
            Self::maybe_finish_shutdown(pyself, py);
            return Ok(());
        }
        if phase != TLSPhase::Established || pyself.borrow(py).state.borrow().read_paused {
            return Ok(());
        }
        {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            state.peer_closed = true;
            state.raw_fin = raw_fin;
        }
        match Self::drain_plaintext(pyself, py)? {
            DrainAction::Continue => {}
            DrainAction::Retry | DrainAction::Stop => {
                let _ = Self::flush(pyself, py);
                return Ok(());
            }
        }
        let Some(detected_raw_fin) = Self::detect_raw_fin(pyself, py, raw_fin)? else {
            Self::schedule_read_continuation(pyself, py)?;
            return Ok(());
        };
        let raw_fin = raw_fin || detected_raw_fin;
        if raw_fin {
            Self::begin_shutdown(pyself, py, true)?;
            Self::deliver_eof(pyself, py)?;
        } else {
            Self::deliver_eof(pyself, py)?;
            if pyself.borrow(py).state.borrow().phase == TLSPhase::Established {
                Self::begin_shutdown(pyself, py, false)?;
            }
        }
        Self::maybe_finish_shutdown(pyself, py);
        Ok(())
    }

    fn discard_plaintext(pyself: &Py<Self>, py: Python) -> PyResult<()> {
        loop {
            let result = {
                let transport = pyself.borrow(py);
                let mut state = transport.state.borrow_mut();
                if !matches!(state.phase, TLSPhase::Closing | TLSPhase::Shutdown) {
                    return Ok(());
                }
                let mut buffer = [0u8; 16 * 1024];
                state.conn.reader().read(&mut buffer)
            };
            match result {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(err) => {
                    let pyerr = PyErr::from(err);
                    Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                    return Err(pyerr);
                }
            }
        }
    }

    fn maybe_finish_shutdown(pyself: &Py<Self>, py: Python) {
        let should_finish = {
            let transport = pyself.borrow(py);
            let state = transport.state.borrow();
            state.phase == TLSPhase::Shutdown
                && state.peer_closed
                && state.eof_delivered
                && state.out.is_empty()
                && state.pending.is_empty()
                && !state.conn.wants_write()
                && (state.close_notify_queued || state.raw_fin)
        };
        if should_finish {
            Self::finish(pyself, py, None);
        }
    }

    fn deliver_eof(pyself: &Py<Self>, py: Python) -> PyResult<()> {
        let app = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.eof_delivered {
                return Ok(());
            }
            state.eof_delivered = true;
            state.app.clone()
        };
        if let Some(callback) = &app.eof_received
            && let Err(err) = callback.call0(py)
        {
            return Err(Self::fail_callback(pyself, py, &app, "eof_received", err));
        }
        Ok(())
    }

    fn read_preread(state: &mut TLSTCPState) -> std::io::Result<Option<usize>> {
        while state.preread.front().is_some_and(|chunk| chunk.remaining() == 0) {
            state.preread.pop_front();
        }
        let result = {
            let TLSTCPState { preread, conn, .. } = state;
            let Some(chunk) = preread.front_mut() else {
                return Ok(None);
            };
            let mut input = chunk.as_slice();
            conn.read_tls(&mut input)
        };
        match result {
            Ok(read) => {
                let chunk = state.preread.front_mut().unwrap();
                chunk.off += read;
                if chunk.remaining() == 0 {
                    state.preread.pop_front();
                }
                Ok(Some(read))
            }
            Err(err) => Err(err),
        }
    }

    fn process_packets(pyself: &Py<Self>, py: Python) -> PyResult<bool> {
        let process_result = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            state.conn.process_new_packets()
        };
        match process_result {
            Ok(io_state) => Ok(io_state.peer_has_closed()),
            Err(err) => {
                let verification = matches!(err, rustls::Error::InvalidCertificate(_));
                let pyerr = Self::ssl_error(py, err.to_string(), verification);
                {
                    let transport = pyself.borrow(py);
                    let mut state = transport.state.borrow_mut();
                    if state.phase != TLSPhase::Closed {
                        _ = Self::flush_state(&transport, &mut state, false);
                    }
                }
                Self::finish(pyself, py, Some(pyerr.clone_ref(py)));
                Err(pyerr)
            }
        }
    }

    fn process_preread_blocked(pyself: &Py<Self>, py: Python) -> PyResult<()> {
        let peer_closed = Self::process_packets(pyself, py)?;
        Self::maybe_handshake_complete(pyself, py);
        if matches!(
            pyself.borrow(py).state.borrow().phase,
            TLSPhase::Failing | TLSPhase::Closed
        ) {
            return Ok(());
        }
        if peer_closed {
            pyself.borrow(py).state.borrow_mut().peer_closed = true;
            let _ = Self::flush(pyself, py);
            return Self::handle_eof(pyself, py, false);
        }
        if pyself.borrow(py).state.borrow().phase == TLSPhase::Established {
            match Self::drain_plaintext(pyself, py)? {
                DrainAction::Continue => {}
                DrainAction::Retry | DrainAction::Stop => {
                    let _ = Self::flush(pyself, py);
                    return Ok(());
                }
            }
        }
        Self::flush(pyself, py)?;
        Self::schedule_read_continuation(pyself, py)
    }

    pub(crate) fn finish(pyself: &Py<Self>, py: Python, error: Option<PyErr>) {
        let fd = pyself.borrow(py).fd;
        let pyloop = pyself.borrow(py).pyloop.clone_ref(py);
        if pyself.borrow(py).state.borrow().phase != TLSPhase::Closed {
            pyloop.get().tls_upgraded_untrack(py, fd, pyself);
        }
        let (pyloop, waiter, server, notify, reg, stream, conn_lost, proto, pending, out, stored_error) = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.phase == TLSPhase::Closed {
                return;
            }
            state.phase = TLSPhase::Closed;
            let pending = std::mem::take(&mut state.pending);
            let out = std::mem::take(&mut state.out);
            state.pending_size = 0;
            state.out_dsize = 0;
            state.write_paused = false;
            let stored_error = state.write_error.take();
            if let Some(flag) = state.timer.take() {
                flag.store(true, Ordering::Relaxed);
            }
            let notify = state.app_connected && !state.conn_lost;
            if notify {
                state.conn_lost = true;
            }
            (
                pyloop,
                state.waiter.take(),
                state.server.take(),
                notify,
                transport.io_reg(),
                state.stream.take(),
                state.app.connection_lost.clone_ref(py),
                state.app.proto.clone_ref(py),
                pending,
                out,
                stored_error,
            )
        };
        if let Some(server) = server {
            server.borrow(py).untrack(fd, pyself);
        }
        let error = stored_error.or(error);
        if let Some(reg) = &reg {
            reg.sched.disarm_r();
            reg.sched.disarm_w();
        }
        if let Some(reg) = &reg {
            pyloop.get().tls_stream_close(py, fd, reg);
        } else {
            pyloop.get().tls_stream_close_unregistered(fd, pyself);
        }
        if let Some(stream) = stream {
            _ = stream.shutdown(std::net::Shutdown::Both);
        }
        let sock = pyself.borrow(py).sock.clone_ref(py);
        sock.borrow(py).detach_inner(py);
        drop(pending);
        drop(out);

        if let Some(waiter) = waiter
            && !fut_done(py, &waiter)
        {
            let err = error.as_ref().map_or_else(
                || PyConnectionAbortedError::new_err("TLS transport aborted"),
                |err| err.clone_ref(py),
            );
            fut_set_pyerr(py, &waiter, err);
        }

        if notify {
            let callback_error: Py<PyAny> = error
                .as_ref()
                .map_or_else(|| py.None(), |err| err.clone_ref(py).into_value(py).into_any());
            if let Err(err) = conn_lost.call1(py, (callback_error,)) {
                let ctx = LogExc::transport(
                    err,
                    "protocol.connection_lost() failed".into(),
                    proto,
                    pyself.clone_ref(py).into_any(),
                );
                _ = pyloop.get().log_exception(py, ctx);
            }
        }
    }

    fn ssl_error(py: Python, message: String, verification: bool) -> PyErr {
        let ssl = py.import("ssl").expect("ssl module is required");
        let class = if verification {
            ssl.getattr("SSLCertVerificationError")
        } else {
            ssl.getattr("SSLError")
        }
        .expect("ssl exception is required");
        PyErr::from_value(class.call1((message,)).expect("cannot create SSL exception"))
    }
}

impl Drop for TLSTCPTransport {
    fn drop(&mut self) {
        Python::attach(|py| self.sock.get().detach_inner(py));
    }
}

#[pymethods]
impl TLSTCPTransport {
    fn __traverse__(&self, visit: pyo3::gc::PyVisit<'_>) -> Result<(), pyo3::gc::PyTraverseError> {
        if let Ok(state) = self.state.try_borrow() {
            let app = state.app.clone();
            if let Some(server) = &state.server {
                visit.call(server)?;
            }
            drop(state);
            visit.call(&app.proto)?;
            visit.call(&app.connection_made)?;
            visit.call(&app.connection_lost)?;
            if let Some(callback) = &app.eof_received {
                visit.call(callback)?;
            }
            match &app.sink {
                ReadSink::Copied(callback) => visit.call(callback)?,
                ReadSink::Buffered {
                    get_buffer,
                    buffer_updated,
                } => {
                    visit.call(get_buffer)?;
                    visit.call(buffer_updated)?;
                }
            }
        }
        visit.call(&self.sock)?;
        visit.call(&self.sslcontext)?;
        Ok(())
    }

    #[pyo3(signature = (name, default = None))]
    fn get_extra_info(&self, py: Python, name: &str, default: Option<Py<PyAny>>) -> Option<Py<PyAny>> {
        match name {
            "socket" => Some(self.sock.clone_ref(py).into_any()),
            "sockname" => self.sock.call_method0(py, "getsockname").ok(),
            "peername" => self.sock.call_method0(py, "getpeername").ok(),
            "sslcontext" => Some(self.sslcontext.clone_ref(py)),
            "compression" | "ssl_object" => Some(py.None()),
            _ => default,
        }
    }

    fn is_closing(&self) -> bool {
        matches!(
            self.state.borrow().phase,
            TLSPhase::Closing | TLSPhase::Shutdown | TLSPhase::Failing | TLSPhase::Closed
        )
    }

    pub(crate) fn close(pyself: Py<Self>, py: Python) -> PyResult<()> {
        let phase = pyself.borrow(py).state.borrow().phase;
        if matches!(phase, TLSPhase::Failing | TLSPhase::Closed) {
            return Ok(());
        }
        if phase == TLSPhase::Handshaking {
            Self::finish(&pyself, py, None);
            return Ok(());
        }
        Self::begin_shutdown(&pyself, py, false)?;
        Ok(())
    }

    pub(crate) fn abort(pyself: Py<Self>, py: Python) {
        Self::finish(&pyself, py, None);
    }

    fn get_protocol(&self, py: Python) -> Py<PyAny> {
        self.state.borrow().app.proto.clone_ref(py)
    }

    fn set_protocol(pyself: Py<Self>, py: Python, protocol: Py<PyAny>) -> PyResult<()> {
        let (generation, same_object, previous) = {
            let transport = pyself.borrow(py);
            let state = transport.state.borrow();
            (
                state.protocol_generation,
                state.app.proto.as_ptr() == protocol.as_ptr(),
                state.app.clone(),
            )
        };
        let app = AppProtocol::resolve(py, protocol)?;
        let same_methods = same_object && previous.same_methods(&app, py)?;
        let old = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if state.protocol_generation != generation {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "protocol replacement was superseded",
                ));
            }
            if same_methods {
                return Ok(());
            }
            let old = std::mem::replace(&mut state.app, app);
            state.protocol_generation += 1;
            old
        };
        drop(old);
        Ok(())
    }

    fn write(pyself: Py<Self>, py: Python, data: &Bound<PyAny>) -> PyResult<()> {
        if pyself.borrow(py).is_closing() {
            return Ok(());
        }
        let chunk = if let Ok(bytes) = data.cast_exact::<PyBytes>() {
            WriteChunk::py(bytes, 0)
        } else {
            let memoryview = py.import("builtins")?.getattr("memoryview")?.call1((data,))?;
            let bytes = memoryview.call_method0("tobytes")?;
            let bytes = bytes.cast::<PyBytes>()?;
            WriteChunk::py(bytes, 0)
        };
        if chunk.remaining() == 0 {
            return Ok(());
        }
        let pump = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if !matches!(
                state.phase,
                TLSPhase::Handshaking | TLSPhase::Established | TLSPhase::Closing
            ) {
                return Ok(());
            }
            let pump = matches!(state.phase, TLSPhase::Established | TLSPhase::Closing);
            state.pending_size += chunk.remaining();
            state.pending.push_back(chunk);
            pump
        };
        if pump {
            Self::flush_deferred(&pyself, py);
        } else {
            Self::flow_edge(&pyself, py);
        }
        Ok(())
    }

    fn writelines(pyself: Py<Self>, py: Python, data: &Bound<PyAny>) -> PyResult<()> {
        if pyself.borrow(py).is_closing() {
            return Ok(());
        }
        let joined = PyBytes::new(py, b"").call_method1("join", (data,))?;
        Self::write(pyself, py, &joined)
    }

    fn write_eof(&self) -> PyResult<()> {
        Err(PyNotImplementedError::new_err("TLS write_eof is not supported"))
    }

    fn can_write_eof(&self) -> bool {
        false
    }

    fn pause_reading(pyself: Py<Self>, py: Python) {
        let reg = {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                return;
            }
            state.read_paused = true;
            if state.phase == TLSPhase::Established {
                transport.io_reg()
            } else {
                None
            }
        };
        if let Some(reg) = reg {
            reg.sched.disarm_r();
        }
    }

    fn resume_reading(pyself: Py<Self>, py: Python) -> PyResult<()> {
        {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) || !state.read_paused {
                return Ok(());
            }
            state.read_paused = false;
            if let Some(reg) = transport.io_reg() {
                reg.sched.arm_r();
                _ = reg.sched.consume_ready_r();
            }
        }
        Self::schedule_read_continuation(&pyself, py)?;
        Ok(())
    }

    fn is_reading(&self) -> bool {
        let state = self.state.borrow();
        state.phase == TLSPhase::Established && !state.read_paused
    }

    fn get_write_buffer_size(&self) -> usize {
        let state = self.state.borrow();
        state.pending_size + state.out_dsize
    }

    #[pyo3(signature = (high = None, low = None))]
    fn set_write_buffer_limits(pyself: Py<Self>, py: Python, high: Option<usize>, low: Option<usize>) -> PyResult<()> {
        let high = match high {
            Some(value) => value,
            None => match low {
                Some(value) => value
                    .checked_mul(4)
                    .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("write buffer low limit is too large"))?,
                None => 64 * 1024,
            },
        };
        let low = low.unwrap_or(high / 4);
        if high < low {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "high must be >= low must be >= 0",
            ));
        }
        {
            let transport = pyself.borrow(py);
            let mut state = transport.state.borrow_mut();
            state.water_hi = high;
            state.water_lo = low;
        }
        Self::flow_edge(&pyself, py);
        Ok(())
    }

    fn get_write_buffer_limits(&self) -> (usize, usize) {
        let state = self.state.borrow();
        (state.water_lo, state.water_hi)
    }
}

const TLS_ACCEPT_MAX: usize = 64;
const TLS_ACCEPT_RETRY: Duration = Duration::from_secs(1);

struct TLSListener {
    fd: usize,
    family: i32,
    listener: std::net::TcpListener,
    queued: Arc<AtomicBool>,
    registration: Weak<IORegistration>,
}

#[pyclass(frozen, module = "rloop._rloop")]
pub(crate) struct TLSTCPServer {
    #[pyo3(get)]
    _loop: Py<EventLoop>,
    _sockets: Vec<Py<PseudoSocket>>,
    closed: Arc<AtomicBool>,
    serving: AtomicBool,
    listeners: Mutex<Vec<TLSListener>>,
    clients: Mutex<HashMap<usize, Py<TLSTCPTransport>>>,
    protocol_factory: Py<PyAny>,
    config: Arc<ServerConfig>,
    sslcontext: Py<PyAny>,
    handshake_timeout: Duration,
    shutdown_timeout: Duration,
    backlog: i32,
}

impl TLSTCPServer {
    pub(crate) fn from_fds(
        py: Python,
        pyloop: &Py<EventLoop>,
        rsocks: Vec<(i32, i32, i32, i32)>,
        protocol_factory: Py<PyAny>,
        backlog: i32,
        config: Arc<ServerConfig>,
        sslcontext: Py<PyAny>,
        handshake_timeout: Duration,
        shutdown_timeout: Duration,
    ) -> PyResult<Self> {
        struct FdGuard(Vec<i32>);
        impl Drop for FdGuard {
            fn drop(&mut self) {
                for fd in self.0.drain(..) {
                    unsafe {
                        libc::close(fd);
                    }
                }
            }
        }

        let mut guard = FdGuard(rsocks.iter().map(|sock| sock.0).collect());
        let closed = Arc::new(AtomicBool::new(false));
        let mut listeners = Vec::with_capacity(rsocks.len());
        let mut sockets = Vec::with_capacity(rsocks.len());
        for (fd, family, stype, proto) in rsocks {
            if family != libc::AF_INET && family != libc::AF_INET6 {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "TLS listeners require an INET stream socket",
                ));
            }
            let sock = unsafe { socket2::Socket::from_raw_fd(fd) };
            let stdl: std::net::TcpListener = sock.into();
            guard.0.retain(|candidate| *candidate != fd);
            stdl.set_nonblocking(true)?;
            listeners.push(TLSListener {
                fd: fd as usize,
                family,
                listener: stdl,
                queued: Arc::new(AtomicBool::new(false)),
                registration: Weak::new(),
            });
            sockets.push(Py::new(
                py,
                PseudoSocket::new(fd, family, stype, proto, closed.clone()),
            )?);
        }
        Ok(Self {
            _loop: pyloop.clone_ref(py),
            _sockets: sockets,
            closed,
            serving: AtomicBool::new(false),
            listeners: Mutex::new(listeners),
            clients: Mutex::new(HashMap::new()),
            protocol_factory,
            config,
            sslcontext,
            handshake_timeout,
            shutdown_timeout,
            backlog,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn listener_reservations(&self) -> Vec<(usize, Arc<AtomicBool>)> {
        self.listeners
            .lock()
            .unwrap()
            .iter()
            .map(|listener| (listener.fd, listener.queued.clone()))
            .collect()
    }

    pub(crate) fn set_listener_registration(&self, fd: usize, registration: Weak<IORegistration>) {
        if let Some(listener) = self
            .listeners
            .lock()
            .unwrap()
            .iter_mut()
            .find(|listener| listener.fd == fd)
        {
            listener.registration = registration;
        }
    }

    pub(crate) fn track(&self, py: Python, fd: usize, transport: &Py<TLSTCPTransport>) {
        self.clients.lock().unwrap().insert(fd, transport.clone_ref(py));
    }

    pub(crate) fn untrack(&self, fd: usize, transport: &Py<TLSTCPTransport>) {
        let mut clients = self.clients.lock().unwrap();
        let remove = clients
            .get(&fd)
            .is_some_and(|current| current.as_ptr() == transport.as_ptr());
        if remove {
            clients.remove(&fd);
        }
    }

    fn client_snapshot(&self, py: Python) -> Vec<Py<TLSTCPTransport>> {
        self.clients
            .lock()
            .unwrap()
            .values()
            .map(|client| client.clone_ref(py))
            .collect()
    }

    fn accept(&self, fd: usize) -> std::io::Result<Option<std::net::TcpStream>> {
        let mut listeners = self.listeners.lock().unwrap();
        let Some(listener) = listeners.iter_mut().find(|listener| listener.fd == fd) else {
            return Ok(None);
        };
        match listener.listener.accept() {
            Ok((stream, _)) => Ok(Some(stream)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn report_error(pyself: &Py<Self>, py: Python, err: PyErr, message: &str) {
        let ctx = LogExc::cb_handle(err, message.into(), pyself.clone_ref(py).into_any());
        _ = pyself.borrow(py)._loop.get().log_exception(py, ctx);
    }

    fn close_listeners(pyself: &Py<Self>, py: Python) {
        let listeners = {
            let server = pyself.borrow(py);
            let mut guard = server.listeners.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for listener in listeners {
            if let Some(registration) = listener.registration.upgrade() {
                pyself
                    .borrow(py)
                    ._loop
                    .get()
                    .tls_listener_rem(listener.fd, &registration);
            }
            drop(listener);
        }
    }

    pub(crate) fn close_server(pyself: Py<Self>, py: Python) {
        if pyself.borrow(py).closed.swap(true, Ordering::AcqRel) {
            return;
        }
        pyself.borrow(py).serving.store(false, Ordering::Release);
        Self::close_listeners(&pyself, py);
        let clients = pyself.borrow(py).client_snapshot(py);
        for client in clients {
            TLSTCPTransport::finish(&client, py, None);
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn start_server(pyself: Py<Self>, py: Python) -> PyResult<()> {
        if !pyself.borrow(py).is_open() {
            return Err(pyo3::exceptions::PyRuntimeError::new_err("TLS server is closed"));
        }
        if pyself.borrow(py).serving.load(Ordering::Acquire) {
            return Ok(());
        }
        let listeners = {
            let server = pyself.borrow(py);
            server
                .listeners
                .lock()
                .unwrap()
                .iter()
                .map(|listener| (listener.fd, listener.registration.clone()))
                .collect::<Vec<_>>()
        };
        let result = (|| -> PyResult<()> {
            for (fd, registration) in listeners {
                let registration = registration
                    .upgrade()
                    .ok_or_else(|| pyo3::exceptions::PyRuntimeError::new_err("TLS listener reservation is missing"))?;
                let backlog = pyself.borrow(py).backlog;
                if unsafe { libc::listen(fd as i32, backlog) } != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                if !pyself.borrow(py)._loop.get().tls_listener_current(fd, &registration) {
                    return Err(pyo3::exceptions::PyRuntimeError::new_err(
                        "TLS listener registration is stale",
                    ));
                }
                pyself.borrow(py)._loop.get().tls_listener_arm(&registration)?;
            }
            pyself.borrow(py).serving.store(true, Ordering::Release);
            Ok(())
        })();
        if let Err(err) = result {
            Self::close_server(pyself, py);
            return Err(err);
        }
        Ok(())
    }

    fn streams_close(pyself: Py<Self>, py: Python) {
        let clients = pyself.borrow(py).client_snapshot(py);
        for client in clients {
            if let Err(err) = TLSTCPTransport::close(client, py) {
                Self::report_error(&pyself, py, err, "TLS client close failed");
            }
        }
    }

    fn streams_abort(pyself: Py<Self>, py: Python) {
        let clients = pyself.borrow(py).client_snapshot(py);
        for client in clients {
            TLSTCPTransport::finish(&client, py, None);
        }
    }
}

#[pymethods]
impl TLSTCPServer {
    #[getter(_sockets)]
    fn get_sockets(&self, py: Python) -> Vec<Py<PseudoSocket>> {
        if self.closed.load(Ordering::Acquire) {
            return Vec::new();
        }
        self._sockets.iter().map(|socket| socket.clone_ref(py)).collect()
    }

    fn _start_serving(pyself: Py<Self>, py: Python) -> PyResult<()> {
        Self::start_server(pyself, py)
    }

    fn _is_serving(&self) -> bool {
        self.serving.load(Ordering::Acquire)
    }

    fn _close(pyself: Py<Self>, py: Python) {
        Self::close_server(pyself, py);
    }

    fn _streams_close(pyself: Py<Self>, py: Python) {
        Self::streams_close(pyself, py);
    }

    fn _streams_abort(pyself: Py<Self>, py: Python) {
        Self::streams_abort(pyself, py);
    }

    fn __traverse__(&self, visit: pyo3::gc::PyVisit<'_>) -> Result<(), pyo3::gc::PyTraverseError> {
        visit.call(&self._loop)?;
        for socket in &self._sockets {
            visit.call(socket)?;
        }
        if let Ok(clients) = self.clients.try_lock() {
            for client in clients.values() {
                visit.call(client)?;
            }
        }
        visit.call(&self.protocol_factory)?;
        visit.call(&self.sslcontext)?;
        Ok(())
    }
}

pub(crate) struct TLSTCPListenerHandle {
    pub server: Py<TLSTCPServer>,
    pub fd: usize,
    pub registration: Weak<IORegistration>,
    pub queued: Arc<AtomicBool>,
}

impl TLSTCPListenerHandle {
    fn reschedule(&self, py: Python, event_loop: &EventLoop, delay: Option<Duration>) {
        self.queued.store(true, Ordering::Release);
        let handle = Self {
            server: self.server.clone_ref(py),
            fd: self.fd,
            registration: self.registration.clone(),
            queued: self.queued.clone(),
        };
        if let Err(err) = event_loop.schedule_handle(handle, delay) {
            self.queued.store(false, Ordering::Release);
            TLSTCPServer::report_error(&self.server, py, PyErr::from(err), "TLS listener scheduling failed");
        }
    }

    fn connection_error(&self, py: Python, event_loop: &EventLoop, err: PyErr) {
        TLSTCPServer::report_error(&self.server, py, err, "TLS accepted connection failed");
        let _ = event_loop;
    }
}

impl Handle for TLSTCPListenerHandle {
    fn run(&self, py: Python, event_loop: &EventLoop, _state: &mut EventLoopRunState) {
        self.queued.store(false, Ordering::Release);
        let Some(registration) = self.registration.upgrade() else {
            return;
        };
        if !self.server.borrow(py).is_open() || !event_loop.tls_listener_current(self.fd, &registration) {
            return;
        }
        let (factory, config, sslcontext, pyloop, family, handshake_timeout, shutdown_timeout) = {
            let server = self.server.borrow(py);
            (
                server.protocol_factory.clone_ref(py),
                server.config.clone(),
                server.sslcontext.clone_ref(py),
                server._loop.clone_ref(py),
                server
                    .listeners
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|listener| listener.fd == self.fd)
                    .map(|listener| listener.family),
                server.handshake_timeout,
                server.shutdown_timeout,
            )
        };
        let Some(family) = family else {
            return;
        };
        let mut accepted = 0;
        loop {
            if accepted >= TLS_ACCEPT_MAX {
                self.reschedule(py, event_loop, None);
                return;
            }
            let stream = match self.server.borrow(py).accept(self.fd) {
                Ok(Some(stream)) => stream,
                Ok(None) => return,
                Err(err)
                    if err.kind() == std::io::ErrorKind::Interrupted
                        || err.kind() == std::io::ErrorKind::ConnectionAborted =>
                {
                    continue;
                }
                Err(err) => {
                    TLSTCPServer::report_error(&self.server, py, PyErr::from(err), "TLS listener accept failed");
                    self.reschedule(py, event_loop, Some(TLS_ACCEPT_RETRY));
                    return;
                }
            };
            accepted += 1;
            if !self.server.borrow(py).is_open() || !event_loop.tls_listener_current(self.fd, &registration) {
                return;
            }
            let protocol = match factory.call0(py) {
                Ok(protocol) => protocol,
                Err(err) => {
                    self.connection_error(py, event_loop, err);
                    continue;
                }
            };
            if !self.server.borrow(py).is_open() || !event_loop.tls_listener_current(self.fd, &registration) {
                return;
            }
            let app = match AppProtocol::resolve(py, protocol) {
                Ok(app) => app,
                Err(err) => {
                    self.connection_error(py, event_loop, err);
                    continue;
                }
            };
            if !self.server.borrow(py).is_open() || !event_loop.tls_listener_current(self.fd, &registration) {
                return;
            }
            let mut conn = match ServerConnection::new(config.clone()) {
                Ok(conn) => conn,
                Err(err) => {
                    self.connection_error(
                        py,
                        event_loop,
                        pyo3::exceptions::PyRuntimeError::new_err(err.to_string()),
                    );
                    continue;
                }
            };
            conn.set_buffer_limit(None);
            let stream = match stream.set_nonblocking(true).map(|()| TcpStream::from_std(stream)) {
                Ok(stream) => stream,
                Err(err) => {
                    self.connection_error(py, event_loop, PyErr::from(err));
                    continue;
                }
            };
            if family == libc::AF_INET || family == libc::AF_INET6 {
                _ = stream.set_nodelay(true);
            }
            let transport = TLSTCPTransport::new(
                py,
                &pyloop,
                stream,
                family,
                app,
                Connection::Server(conn),
                sslcontext.clone_ref(py),
                None,
                Some(self.server.clone_ref(py)),
                shutdown_timeout,
            );
            let pytransport = match Py::new(py, transport) {
                Ok(transport) => transport,
                Err(err) => {
                    self.connection_error(py, event_loop, err);
                    continue;
                }
            };
            if let Err(err) = event_loop.tls_stream_register(
                &pytransport,
                py,
                handshake_timeout,
                true,
                Some(self.server.clone_ref(py)),
            ) {
                self.connection_error(py, event_loop, err.clone_ref(py));
                TLSTCPTransport::finish(&pytransport, py, Some(err));
            }
        }
    }
}

pub(crate) struct TLSTCPUpgradeHandle {
    pub transport: Py<TLSTCPTransport>,
    pub handshake_timeout: Duration,
}

impl Handle for TLSTCPUpgradeHandle {
    fn run(&self, py: Python, event_loop: &EventLoop, _state: &mut EventLoopRunState) {
        if self.transport.borrow(py).is_closed() {
            return;
        }
        if let Err(err) = event_loop.tls_stream_activate(&self.transport, py, self.handshake_timeout) {
            let ctx = LogExc::cb_handle(
                err.clone_ref(py),
                "TLS upgrade activation failed".into(),
                self.transport.clone_ref(py).into_any(),
            );
            _ = event_loop.log_exception(py, ctx);
            TLSTCPTransport::finish(&self.transport, py, Some(err));
        }
    }
}

pub(crate) struct TLSTCPReadHandle {
    pub transport: Py<TLSTCPTransport>,
}

impl Handle for TLSTCPReadHandle {
    fn run(&self, py: Python, _event_loop: &EventLoop, _state: &mut EventLoopRunState) {
        let transport = &self.transport;
        transport.borrow(py).state.borrow_mut().read_resume_pending = false;
        if transport.borrow(py).is_closed() {
            return;
        }
        let mut work = 0usize;
        let mut iterations = 0usize;

        loop {
            let (phase, peer_closed, raw_fin, paused) = {
                let transport_ref = transport.borrow(py);
                let state = transport_ref.state.borrow();
                (state.phase, state.peer_closed, state.raw_fin, state.read_paused)
            };
            if matches!(phase, TLSPhase::Failing | TLSPhase::Closed) {
                return;
            }
            if phase == TLSPhase::Established && peer_closed {
                if TLSTCPTransport::handle_eof(transport, py, raw_fin).is_err() {
                    return;
                }
                return;
            }
            if matches!(phase, TLSPhase::Closing | TLSPhase::Shutdown) {
                if TLSTCPTransport::discard_plaintext(transport, py).is_err() {
                    return;
                }
                if peer_closed && TLSTCPTransport::handle_eof(transport, py, raw_fin).is_err() {
                    return;
                }
                if peer_closed {
                    return;
                }
            } else if phase == TLSPhase::Established && paused {
                return;
            }
            if phase == TLSPhase::Established {
                match TLSTCPTransport::drain_plaintext(transport, py) {
                    Ok(DrainAction::Continue) => {}
                    Ok(DrainAction::Retry | DrainAction::Stop) => {
                        let _ = TLSTCPTransport::flush(transport, py);
                        return;
                    }
                    Err(_) => return,
                }
                if transport.borrow(py).state.borrow().read_paused {
                    return;
                }
            }

            let preread_active = !transport.borrow(py).state.borrow().preread.is_empty();
            let read = if preread_active {
                let result = {
                    let transport_ref = transport.borrow(py);
                    let mut state = transport_ref.state.borrow_mut();
                    if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                        return;
                    }
                    TLSTCPTransport::read_preread(&mut state)
                };
                match result {
                    Ok(Some(read)) if read > 0 => read,
                    Ok(Some(_) | None) => {
                        _ = TLSTCPTransport::process_preread_blocked(transport, py);
                        return;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        _ = TLSTCPTransport::process_preread_blocked(transport, py);
                        return;
                    }
                    Err(err) => {
                        let pyerr = PyErr::from(err);
                        TLSTCPTransport::finish(transport, py, Some(pyerr));
                        return;
                    }
                }
            } else {
                let transport_ref = transport.borrow(py);
                let mut state = transport_ref.state.borrow_mut();
                if matches!(state.phase, TLSPhase::Failing | TLSPhase::Closed) {
                    return;
                }
                let result = {
                    let TLSTCPState { conn, stream, .. } = &mut *state;
                    let stream = stream.as_mut().unwrap();
                    conn.read_tls(stream)
                };
                match result {
                    Ok(read) => read,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::UnexpectedEof && state.phase == TLSPhase::Established =>
                    {
                        0
                    }
                    Err(err) => {
                        let pyerr = PyErr::from(err);
                        drop(state);
                        drop(transport_ref);
                        TLSTCPTransport::finish(transport, py, Some(pyerr));
                        return;
                    }
                }
            };

            if read == 0 {
                if TLSTCPTransport::handle_eof(transport, py, false).is_err() {
                    return;
                }
                return;
            }

            let Ok(peer_closed) = TLSTCPTransport::process_packets(transport, py) else {
                return;
            };
            TLSTCPTransport::maybe_handshake_complete(transport, py);
            if matches!(
                transport.borrow(py).state.borrow().phase,
                TLSPhase::Failing | TLSPhase::Closed
            ) {
                return;
            }
            if peer_closed {
                transport.borrow(py).state.borrow_mut().peer_closed = true;
                let _ = TLSTCPTransport::flush(transport, py);
                if TLSTCPTransport::handle_eof(transport, py, false).is_err() {
                    return;
                }
                return;
            }
            if transport.borrow(py).state.borrow().phase == TLSPhase::Established {
                match TLSTCPTransport::drain_plaintext(transport, py) {
                    Ok(DrainAction::Continue) => {}
                    Ok(DrainAction::Retry | DrainAction::Stop) => {
                        let _ = TLSTCPTransport::flush(transport, py);
                        return;
                    }
                    Err(_) => return,
                }
            }
            if TLSTCPTransport::flush(transport, py).is_err() {
                return;
            }
            TLSTCPTransport::maybe_finish_shutdown(transport, py);
            work += read;
            iterations += 1;
            if work >= TLS_READ_BUDGET || iterations >= TLS_READ_MAX_ITERATIONS {
                let _ = TLSTCPTransport::schedule_read_continuation(transport, py);
                let _ = TLSTCPTransport::flush(transport, py);
                return;
            }
        }
    }
}

pub(crate) struct TLSTCPWriteHandle {
    pub transport: Py<TLSTCPTransport>,
}

impl Handle for TLSTCPWriteHandle {
    fn run(&self, py: Python, _event_loop: &EventLoop, _state: &mut EventLoopRunState) {
        let (closed, error, phase) = {
            let transport = self.transport.borrow(py);
            let mut state = transport.state.borrow_mut();
            (state.phase == TLSPhase::Closed, state.write_error.take(), state.phase)
        };
        if closed {
            return;
        }
        if let Some(err) = error {
            TLSTCPTransport::finish(&self.transport, py, Some(err));
            return;
        }
        if phase == TLSPhase::Failing {
            TLSTCPTransport::finish(&self.transport, py, None);
            return;
        }
        if TLSTCPTransport::flush(&self.transport, py).is_err() {
            return;
        }
        TLSTCPTransport::maybe_handshake_complete(&self.transport, py);
        let _ = TLSTCPTransport::flush(&self.transport, py);
        TLSTCPTransport::maybe_finish_shutdown(&self.transport, py);
    }
}

pub(crate) struct TLSTCPTimeoutHandle {
    pub kind: TimeoutKind,
    pub fd: usize,
    pub registration: Weak<IORegistration>,
    pub flag: Arc<AtomicBool>,
    pub timeout: Duration,
}

impl Handle for TLSTCPTimeoutHandle {
    fn cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed) || self.registration.upgrade().is_none()
    }

    fn run(&self, py: Python, event_loop: &EventLoop, _state: &mut EventLoopRunState) {
        if self.cancelled() {
            return;
        }
        let Some(registration) = self.registration.upgrade() else {
            return;
        };
        let Some(transport) = event_loop.get_tls_transport(self.fd, py) else {
            return;
        };
        let current = {
            let transport_ref = transport.borrow(py);
            let current_reg = transport_ref.io_reg();
            let timer_matches = transport_ref
                .state
                .borrow()
                .timer
                .as_ref()
                .is_some_and(|flag| Arc::ptr_eq(flag, &self.flag));
            let phase = transport_ref.state.borrow().phase;
            (current_reg, timer_matches, phase)
        };
        let phase_matches = match self.kind {
            TimeoutKind::Handshake => current.2 == TLSPhase::Handshaking,
            TimeoutKind::Shutdown => matches!(current.2, TLSPhase::Closing | TLSPhase::Shutdown),
        };
        if !current.0.is_some_and(|current| Arc::ptr_eq(&current, &registration)) || !current.1 || !phase_matches {
            return;
        }
        let err = match self.kind {
            TimeoutKind::Handshake => PyConnectionAbortedError::new_err(format!(
                "SSL handshake is taking longer than {} seconds: aborting the connection",
                self.timeout.as_secs_f64()
            )),
            TimeoutKind::Shutdown => PyTimeoutError::new_err("SSL shutdown timed out"),
        };
        TLSTCPTransport::finish(&transport, py, Some(err));
    }
}

pub(crate) fn init_pymodule(module: &Bound<PyModule>) -> PyResult<()> {
    module.add_class::<TLSTCPTransport>()?;
    module.add_class::<TLSTCPServer>()?;
    Ok(())
}
