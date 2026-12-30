import asyncio
import asyncio.streams
import socket
import ssl
import threading
from pathlib import Path

import pytest

import rloop


CERTS = Path(__file__).parent / 'certs'


class StdlibTLSServer:
    def __init__(
        self, version=None, *, greeting=b'hello', alpn=None, silent=False, raw_eof=False, handler=None, certfile=None
    ):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(certfile or CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')
        if version is not None:
            self.context.minimum_version = version
            self.context.maximum_version = version
        if alpn is not None:
            self.context.set_alpn_protocols(alpn)
        self.greeting = greeting
        self.silent = silent
        self.raw_eof = raw_eof
        self.handler = handler
        self.listener = socket.socket()
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(('127.0.0.1', 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.stop = threading.Event()
        self.client_hello = threading.Event()
        self.peer_closed = threading.Event()
        self.errors = []
        self.version = None
        self.alpn = None
        self.thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *args):
        self.stop.set()
        self.listener.close()
        self.thread.join(4)
        assert not self.thread.is_alive()

    def _serve(self):
        conn = None
        try:
            conn, _ = self.listener.accept()
            conn.settimeout(3)
            if self.raw_eof:
                conn.close()
                return
            if self.silent:
                data = conn.recv(4096)
                if not data:
                    self.peer_closed.set()
                    return
                self.client_hello.set()
                while not self.stop.is_set():
                    data = conn.recv(4096)
                    if not data:
                        self.peer_closed.set()
                        break
                return
            with self.context.wrap_socket(conn, server_side=True) as tls:
                conn = None
                self.version = tls.version()
                self.alpn = tls.selected_alpn_protocol()
                if self.handler is not None:
                    self.handler(tls)
                    return
                if self.greeting:
                    tls.sendall(self.greeting)
                try:
                    tls.recv(1)
                except (OSError, ssl.SSLError):
                    pass
        except BaseException as exc:
            self.errors.append(exc)
        finally:
            if conn is not None:
                conn.close()
            self.listener.close()


class ClientProtocol(asyncio.Protocol):
    def __init__(self, loop):
        self.loop = loop
        self.events = []
        self.data_event = loop.create_future()
        self.closed_event = loop.create_future()

    def connection_made(self, transport):
        self.events.append('made')

    def data_received(self, data):
        self.events.append(('data', data))
        if not self.data_event.done():
            self.data_event.set_result(data)

    def connection_lost(self, exc):
        self.events.append(('lost', exc))
        if not self.closed_event.done():
            self.closed_event.set_result(exc)


class BufferedClient(asyncio.BufferedProtocol):
    def __init__(self, loop, expected, buffer_size=7):
        self.loop = loop
        self.expected = expected
        self.buffer_size = buffer_size
        self.events = []
        self.data = bytearray()
        self.done = loop.create_future()
        self.closed_event = loop.create_future()
        self.lost = []

    def connection_made(self, transport):
        self.transport = transport
        self.events.append('made')

    def get_buffer(self, size_hint):
        self.events.append(('get', size_hint))
        self.buffer = bytearray(self.buffer_size)
        return self.buffer

    def buffer_updated(self, nbytes):
        self.events.append(('upd', nbytes))
        self.data.extend(self.buffer[:nbytes])
        self.buffer.extend(b'q')
        if len(self.data) >= self.expected and not self.done.done():
            self.done.set_result(None)

    def connection_lost(self, exc):
        self.lost.append(exc)
        if not self.closed_event.done():
            self.closed_event.set_result(exc)


class EOFClient(ClientProtocol):
    def __init__(self, loop):
        super().__init__(loop)
        self.loop = loop

    def connection_made(self, transport):
        super().connection_made(transport)
        self.eof_event = self.loop.create_future()
        self.eof_calls = 0

    def eof_received(self):
        self.eof_calls += 1
        if not self.eof_event.done():
            self.eof_event.set_result(None)
        return False


def make_client_context(version=None, cafile='ca-cert.pem'):
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=CERTS / cafile)
    if version is not None:
        context.minimum_version = version
        context.maximum_version = version
    return context


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_client_handshake_and_server_first_data(loop, version):
    with StdlibTLSServer(version=version, alpn=['http/1.1']) as server:
        context = make_client_context(version)
        context.set_alpn_protocols(['http/1.1'])
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            assert protocol.events[0] == 'made'
            assert transport.get_extra_info('sslcontext') is context
            assert transport.get_extra_info('ssl_object') is None
            assert transport.get_extra_info('compression') is None
            transport.abort()
            await asyncio.wait_for(protocol.closed_event, 2)

        loop.run_until_complete(main())
        assert server.version == version.name.replace('_', '.')
        assert server.alpn == 'http/1.1'


def test_tls_client_ssl_true_uses_captured_default_roots(loop, tmp_path, monkeypatch):
    monkeypatch.setenv('SSL_CERT_FILE', str(CERTS / 'ca-cert.pem'))
    monkeypatch.setenv('SSL_CERT_DIR', str(tmp_path))
    with StdlibTLSServer() as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=True,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.abort()

        loop.run_until_complete(main())


@pytest.mark.parametrize(
    ('cafile', 'hostname'),
    [('other-ca-cert.pem', 'localhost'), ('ca-cert.pem', 'wronghost')],
)
def test_tls_client_verification_failure_has_no_application_callbacks(loop, cafile, hostname):
    with StdlibTLSServer() as server:
        context = make_client_context(cafile=cafile)
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname=hostname,
                ssl_handshake_timeout=2,
            )

        with pytest.raises(ssl.SSLError):
            loop.run_until_complete(main())
        assert protocol.events == []


def test_tls_client_handshake_timeout(loop):
    with StdlibTLSServer(silent=True) as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=0.05,
            )

        with pytest.raises(ConnectionAbortedError):
            loop.run_until_complete(main())
        assert protocol.events == []


def test_tls_client_handshake_cancellation(loop):
    with StdlibTLSServer(silent=True) as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)

        async def main():
            task = asyncio.ensure_future(
                loop.create_connection(
                    lambda: protocol,
                    '127.0.0.1',
                    server.port,
                    ssl=context,
                    server_hostname='localhost',
                    ssl_handshake_timeout=2,
                )
            )

            async def wait_for_client_hello():
                while not server.client_hello.is_set():
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_client_hello(), 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

        loop.run_until_complete(main())
        assert protocol.events == []
        assert server.peer_closed.wait(2)


def test_tls_client_raw_eof_during_handshake(loop):
    with StdlibTLSServer(raw_eof=True) as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )

        with pytest.raises((ConnectionResetError, ssl.SSLError)):
            loop.run_until_complete(main())
        assert protocol.events == []


def test_tls_client_connection_made_error_notifies_connection_lost(loop):
    error = RuntimeError('connection_made failed')

    class RaisingProtocol(ClientProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            raise error

    with StdlibTLSServer() as server:
        context = make_client_context()
        protocol = RaisingProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )

        with pytest.raises(RuntimeError, match='connection_made failed'):
            loop.run_until_complete(main())
        assert protocol.events[0] == 'made'
        assert protocol.events[1][0] == 'lost'
        assert protocol.events[1][1] is error


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_client_application_writes_are_ordered_and_owned(loop, version):
    first = b'a' * 100_000
    mutable = bytearray(b'b' * 100_000)
    expected_mutable = bytes(mutable)
    third = b'c' * 100_000
    fourth = b'd' * 100_000
    expected = first + expected_mutable + third + fourth
    received = []

    def handler(tls):
        data = bytearray()
        while len(data) < len(expected):
            chunk = tls.recv(min(65_536, len(expected) - len(data)))
            if not chunk:
                break
            data.extend(chunk)
        received.append(bytes(data))
        tls.sendall(b'ok')
        tls.recv(1)

    with StdlibTLSServer(version=version, handler=handler) as server:
        context = make_client_context(version)
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            transport.write(first)
            transport.write(mutable)
            mutable[:] = b'z' * len(mutable)
            transport.writelines([third, memoryview(fourth)])
            assert await asyncio.wait_for(protocol.data_event, 5) == b'ok'
            transport.abort()

        loop.run_until_complete(main())
        assert received == [expected]


def test_tls_client_flow_control_and_reentrant_write(loop):
    payload = b'x' * (8 * 1024 * 1024)
    extra = b'extra'
    expected = payload + extra
    release = threading.Event()
    received = []

    def handler(tls):
        release.wait(5)
        data = bytearray()
        while len(data) < len(expected):
            chunk = tls.recv(min(65_536, len(expected) - len(data)))
            if not chunk:
                break
            data.extend(chunk)
        received.append(bytes(data))
        tls.sendall(b'ok')
        tls.recv(1)

    class FlowProtocol(ClientProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.transport = transport
            self.pauses = 0
            self.resumes = 0
            self.pause_event = loop.create_future()

        def pause_writing(self):
            self.pauses += 1
            self.transport.write(extra)
            if not self.pause_event.done():
                self.pause_event.set_result(None)

        def resume_writing(self):
            self.resumes += 1

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = FlowProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            with pytest.raises(ValueError):
                transport.set_write_buffer_limits(high=1, low=2)
            transport.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            transport.write(payload)
            assert transport.get_write_buffer_size() > 64 * 1024
            await asyncio.wait_for(protocol.pause_event, 2)
            release.set()
            assert await asyncio.wait_for(protocol.data_event, 5) == b'ok'
            assert protocol.pauses == 1
            assert protocol.resumes == 1
            assert transport.get_write_buffer_size() == 0
            transport.abort()

        try:
            loop.run_until_complete(main())
        finally:
            release.set()
        assert received == [expected]


def test_tls_client_pause_resume_delivers_buffered_plaintext(loop):
    payload = b'y' * (64 * 1024)
    sent = threading.Event()

    def handler(tls):
        tls.sendall(payload)
        sent.set()
        tls.recv(1)

    class PausingProtocol(ClientProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.transport = transport
            self.data = bytearray()
            self.pauses = 0
            self.paused_event = loop.create_future()

        def data_received(self, data):
            self.data.extend(data)
            if len(self.data) == 16_384:
                self.pauses += 1
                self.transport.pause_reading()
                if not self.paused_event.done():
                    self.paused_event.set_result(None)
            if len(self.data) == len(payload) and not self.data_event.done():
                self.data_event.set_result(None)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = PausingProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.paused_event, 2)

            async def wait_for_send():
                while not sent.is_set():
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_send(), 2)
            transport.resume_reading()
            await asyncio.wait_for(protocol.data_event, 5)
            assert bytes(protocol.data) == payload
            assert protocol.pauses == 1
            transport.abort()

        loop.run_until_complete(main())


@pytest.mark.parametrize('abort_first', [True, False])
def test_tls_client_write_error_is_terminal_and_preserves_error(loop, abort_first):
    release = threading.Event()

    def handler(tls):
        release.wait(5)
        try:
            tls.recv(1)
        except OSError:
            pass

    class WriteErrorProtocol(asyncio.streams.FlowControlMixin):
        def __init__(self):
            super().__init__(loop)
            self.closed_event = loop.create_future()
            self.lost = []

        def connection_made(self, transport):
            self.transport = transport

        def data_received(self, data):
            pass

        def connection_lost(self, exc):
            super().connection_lost(exc)
            self.lost.append(exc)
            if not self.closed_event.done():
                self.closed_event.set_result(exc)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = WriteErrorProtocol()

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            duplicate = transport.get_extra_info('socket').dup()
            duplicate.shutdown(socket.SHUT_WR)
            duplicate.close()
            transport.write(b'x' * 65_536)
            assert transport.is_closing()
            buffered = transport.get_write_buffer_size()
            transport.write(b'y' * 65_536)
            assert transport.get_write_buffer_size() == buffered
            if abort_first:
                transport.abort()
            await asyncio.wait_for(protocol.closed_event, 2)
            assert transport.get_write_buffer_size() == 0

        try:
            loop.run_until_complete(main())
        finally:
            release.set()
    assert len(protocol.lost) == 1
    assert isinstance(protocol.lost[0], BrokenPipeError)
    assert not server.errors


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_client_buffered_protocol_small_buffers(loop, version):
    payload = b'z' * 40_000

    def handler(tls):
        tls.sendall(payload)
        tls.recv(1)

    with StdlibTLSServer(version=version, handler=handler) as server:
        context = make_client_context(version)
        protocol = BufferedClient(loop, len(payload))

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.done, 5)
            assert bytes(protocol.data) == payload
            assert protocol.events[0] == 'made'
            assert all(
                event[0] == 'get' if index % 2 == 1 else event[0] == 'upd'
                for index, event in enumerate(protocol.events[1:], start=1)
            )
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_set_protocol_midstream(loop):
    payload = b'm' * 48_000
    switched = threading.Event()

    def handler(tls):
        tls.sendall(payload[:1])
        switched.wait(5)
        tls.sendall(payload[1:])
        tls.recv(1)

    class SwitchClient(ClientProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.transport = transport
            self.initial = bytearray()
            self.buffered = BufferedClient(loop, len(payload) - 1)

        def data_received(self, data):
            self.initial.extend(data)
            self.transport.set_protocol(self.buffered)
            switched.set()

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = SwitchClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.buffered.done, 5)
            assert bytes(protocol.initial) + bytes(protocol.buffered.data) == payload
            assert transport.get_protocol() is protocol.buffered
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_replace_protocol_inside_get_buffer(loop):
    payload = b'r' * 40_000

    def handler(tls):
        tls.sendall(payload)
        tls.recv(1)

    class ReplaceOnGet(BufferedClient):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.replacement = None
            self.switched = False

        def get_buffer(self, size_hint):
            if not self.switched:
                self.switched = True
                self.replacement = BufferedClient(loop, len(payload))
                self.transport.set_protocol(self.replacement)
            return super().get_buffer(size_hint)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = ReplaceOnGet(loop, len(payload))

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )

            async def wait_for_replacement():
                while protocol.replacement is None:
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_replacement(), 2)
            await asyncio.wait_for(protocol.replacement.done, 5)
            assert bytes(protocol.replacement.data) == payload
            assert not any(event[0] == 'upd' for event in protocol.events)
            assert transport.get_protocol() is protocol.replacement
            transport.abort()

        loop.run_until_complete(main())


@pytest.mark.parametrize(
    ('result', 'error_type'),
    [
        (bytearray(0), RuntimeError),
        (b'bytes', TypeError),
        (None, TypeError),
        (memoryview(bytearray(64))[::2], TypeError),
        (RuntimeError('get_buffer failed'), RuntimeError),
    ],
)
def test_tls_client_invalid_buffer_fails_once(loop, result, error_type):
    def handler(tls):
        tls.sendall(b'x' * 100)
        tls.recv(1)

    class InvalidBufferClient(BufferedClient):
        def get_buffer(self, size_hint):
            self.events.append(('get', size_hint))
            if isinstance(result, BaseException):
                raise result
            return result

        def buffer_updated(self, nbytes):
            raise AssertionError('buffer_updated must not be called')

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = InvalidBufferClient(loop, 100)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.closed_event, 2)
            assert len(protocol.lost) == 1
            assert isinstance(protocol.lost[0], error_type)
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_buffer_updated_error_fails_once(loop):
    error = RuntimeError('buffer_updated failed')

    def handler(tls):
        tls.sendall(b'x' * 100)
        tls.recv(1)

    class UpdateErrorClient(BufferedClient):
        def buffer_updated(self, nbytes):
            raise error

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = UpdateErrorClient(loop, 100)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.closed_event, 2)
            assert len(protocol.lost) == 1
            assert protocol.lost[0] is error
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_pause_inside_get_buffer(loop):
    payload = b'p' * (64 * 1024)
    sent = threading.Event()

    def handler(tls):
        tls.sendall(payload)
        sent.set()
        tls.recv(1)

    class PauseOnGet(BufferedClient):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.paused = False
            self.paused_event = loop.create_future()

        def get_buffer(self, size_hint):
            if not self.paused:
                self.paused = True
                self.transport.pause_reading()
                if not self.paused_event.done():
                    self.paused_event.set_result(None)
            return super().get_buffer(size_hint)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = PauseOnGet(loop, len(payload))

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.paused_event, 2)
            assert not protocol.data

            async def wait_for_send():
                while not sent.is_set():
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_send(), 2)
            transport.resume_reading()
            await asyncio.wait_for(protocol.done, 5)
            assert bytes(protocol.data) == payload
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_set_protocol_back_to_streaming(loop):
    payload = b's' * 48_000
    switched = threading.Event()

    def handler(tls):
        tls.sendall(payload[:1])
        switched.wait(5)
        tls.sendall(payload[1:])
        tls.recv(1)

    class CollectClient(ClientProtocol):
        def __init__(self, loop):
            super().__init__(loop)
            self.data = bytearray()

        def data_received(self, data):
            self.data.extend(data)
            if len(self.data) >= len(payload) - 1 and not self.data_event.done():
                self.data_event.set_result(None)

    class SwitchFromBuffered(BufferedClient):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.ordinary = CollectClient(loop)
            self.switched = False

        def buffer_updated(self, nbytes):
            super().buffer_updated(nbytes)
            if not self.switched:
                self.switched = True
                self.transport.set_protocol(self.ordinary)
                switched.set()

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = SwitchFromBuffered(loop, 1)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.ordinary.data_event, 5)
            assert bytes(protocol.data) + bytes(protocol.ordinary.data) == payload
            assert transport.get_protocol() is protocol.ordinary
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_set_protocol_validation_and_closed_replacement(loop):
    with StdlibTLSServer() as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            with pytest.raises(AttributeError):
                transport.set_protocol(object())
            assert transport.get_protocol() is protocol
            transport.set_protocol(protocol)
            assert transport.get_protocol() is protocol
            transport.abort()
            replacement = ClientProtocol(loop)
            transport.set_protocol(replacement)
            assert transport.get_protocol() is replacement

        loop.run_until_complete(main())


def test_tls_client_buffered_retry_yields_to_callbacks(loop):
    payload = b'r' * (64 * 1024)
    state = {'count': 0, 'calls': 0, 'callback_ran': False, 'current': None}

    def handler(tls):
        tls.sendall(payload)
        tls.recv(1)

    class RetryProtocol(BufferedClient):
        def __init__(self, loop, expected):
            super().__init__(loop, expected, buffer_size=1024)
            state['current'] = self

        def connection_made(self, transport):
            super().connection_made(transport)
            state['transport'] = transport

        def get_buffer(self, size_hint):
            state['calls'] += 1
            if state['calls'] > 1000:
                raise RuntimeError('buffered retry did not yield')
            if not state['callback_ran']:
                state['count'] += 1
                replacement = RetryProtocol(loop, len(payload))
                state['transport'].set_protocol(replacement)
                if state['count'] >= 16:
                    loop.call_soon(self.mark_callback)
            return super().get_buffer(size_hint)

        def mark_callback(self):
            state['callback_ran'] = True

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = RetryProtocol(loop, len(payload))

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )

            async def wait_for_callback():
                while not state['callback_ran']:
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_callback(), 5)
            await asyncio.wait_for(state['current'].done, 5)
            assert bytes(state['current'].data) == payload
            assert state['count'] >= 16
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_same_object_protocol_refreshes_methods(loop):
    payload = b'f' * 1000
    send = threading.Event()

    def handler(tls):
        send.wait(5)
        tls.sendall(payload)
        tls.recv(1)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)
        received = bytearray()

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )

            def replacement(data):
                received.extend(data)
                if not protocol.data_event.done():
                    protocol.data_event.set_result(None)

            protocol.data_received = replacement
            transport.set_protocol(protocol)
            send.set()
            await asyncio.wait_for(protocol.data_event, 5)
            assert bytes(received) == payload
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_large_certificate_chain_handshake(loop, tmp_path):
    chain = tmp_path / 'chain.pem'
    chain.write_text((CERTS / 'leaf-cert.pem').read_text() + (CERTS / 'ca-cert.pem').read_text() * 20)
    der_size = len(ssl.PEM_cert_to_DER_cert((CERTS / 'leaf-cert.pem').read_text()))
    der_size += 20 * len(ssl.PEM_cert_to_DER_cert((CERTS / 'ca-cert.pem').read_text()))
    assert 4096 < der_size < 64 * 1024

    def handler(tls):
        tls.sendall(b'hello')
        tls.recv(1)

    with StdlibTLSServer(handler=handler, certfile=chain) as server:
        context = make_client_context()
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 5) == b'hello'
            transport.abort()

        loop.run_until_complete(main())


def test_tls_client_same_object_set_protocol_does_not_starve(loop):
    payload = b's' * 1000

    def handler(tls):
        tls.sendall(payload)
        tls.recv(1)

    class SelfReplace(BufferedClient):
        def get_buffer(self, size_hint):
            self.transport.set_protocol(self)
            return super().get_buffer(size_hint)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = SelfReplace(loop, len(payload), buffer_size=len(payload))

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
            )
            await asyncio.wait_for(protocol.done, 5)
            assert bytes(protocol.data) == payload
            assert sum(event[0] == 'get' for event in protocol.events) == 1
            transport.abort()

        loop.run_until_complete(main())


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_client_graceful_close(loop, version):
    payload = b'close-' * 10_000
    received = []

    def handler(tls):
        data = bytearray()
        while len(data) < len(payload):
            chunk = tls.recv(min(65_536, len(payload) - len(data)))
            if not chunk:
                break
            data.extend(chunk)
        received.append(bytes(data))
        tls.unwrap().close()

    with StdlibTLSServer(version=version, handler=handler) as server:
        context = make_client_context(version)
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            transport.write(payload)
            transport.close()
            await asyncio.wait_for(protocol.closed_event, 5)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert received == [payload]
            assert protocol.eof_calls == 1
            assert protocol.events[-1] == ('lost', None)

        loop.run_until_complete(main())


def test_tls_client_raw_fin_is_clean_eof(loop):
    def handler(tls):
        raw = socket.socket(fileno=tls.detach())
        raw.shutdown(socket.SHUT_WR)
        raw.close()

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            await asyncio.wait_for(protocol.closed_event, 5)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert protocol.eof_calls == 1
            assert protocol.events[-1] == ('lost', None)

        loop.run_until_complete(main())


def test_tls_client_shutdown_timeout(loop):
    release = threading.Event()

    def handler(tls):
        release.wait(5)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=0.05,
            )
            transport.close()
            await asyncio.wait_for(protocol.closed_event, 3)
            assert protocol.eof_calls == 0
            assert isinstance(protocol.events[-1][1], TimeoutError)
            assert str(protocol.events[-1][1]) == 'SSL shutdown timed out'

        try:
            loop.run_until_complete(main())
        finally:
            release.set()


def test_tls_client_close_while_paused(loop):
    def handler(tls):
        tls.sendall(b'x' * 40_000)
        tls.unwrap().close()

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            transport.pause_reading()
            transport.close()
            await asyncio.wait_for(protocol.closed_event, 5)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert protocol.eof_calls == 1
            assert protocol.events[-1] == ('lost', None)

        loop.run_until_complete(main())


def test_tls_client_large_pending_close(loop):
    payload = b'x' * (8 * 1024 * 1024)
    release = threading.Event()
    received = []

    def handler(tls):
        release.wait(5)
        data = bytearray()
        while len(data) < len(payload):
            chunk = tls.recv(min(65_536, len(payload) - len(data)))
            if not chunk:
                break
            data.extend(chunk)
        received.append(bytes(data))
        tls.unwrap().close()

    class FlowEOFClient(EOFClient):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.pause_event = loop.create_future()

        def pause_writing(self):
            if not self.pause_event.done():
                self.pause_event.set_result(None)

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = FlowEOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=5,
            )
            transport.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            transport.write(payload)
            transport.close()
            await asyncio.wait_for(protocol.pause_event, 2)
            release.set()
            await asyncio.wait_for(protocol.closed_event, 8)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert received == [payload]
            assert protocol.eof_calls == 1

        try:
            loop.run_until_complete(main())
        finally:
            release.set()


def test_tls_client_eof_received_error(loop):
    error = RuntimeError('eof_received failed')

    def handler(tls):
        tls.unwrap().close()

    class ErrorEOFClient(EOFClient):
        def eof_received(self):
            self.eof_calls += 1
            raise error

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = ErrorEOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            await asyncio.wait_for(protocol.closed_event, 5)
            assert len(protocol.events) == 2
            assert protocol.events[-1][0] == 'lost'
            assert protocol.events[-1][1] is error

        loop.run_until_complete(main())


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_client_close_notify_in_final_handshake_flight(loop, version):
    def handler(tls):
        tls.sendall(b'hello')
        tls.unwrap().close()

    with StdlibTLSServer(version=version, handler=handler) as server:
        context = make_client_context(version)
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 5) == b'hello'
            await asyncio.wait_for(protocol.closed_event, 5)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert protocol.eof_calls == 1
            assert protocol.events[-1] == ('lost', None)

        loop.run_until_complete(main())


def test_tls_client_peer_close_while_paused(loop):
    allow_close = threading.Event()
    close_started = threading.Event()

    def handler(tls):
        allow_close.wait(5)
        close_started.set()
        tls.sendall(b'hello')
        tls.unwrap().close()

    with StdlibTLSServer(handler=handler) as server:
        context = make_client_context()
        protocol = EOFClient(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            transport.pause_reading()
            allow_close.set()

            async def wait_for_close():
                while not close_started.is_set():
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_close(), 2)
            for _ in range(10):
                await asyncio.sleep(0)
            assert protocol.eof_calls == 0
            transport.resume_reading()
            await asyncio.wait_for(protocol.closed_event, 5)
            await asyncio.wait_for(protocol.eof_event, 2)
            assert protocol.eof_calls == 1
            assert protocol.events[-1] == ('lost', None)

        loop.run_until_complete(main())


def test_tls_client_huge_shutdown_timeout_is_rejected(loop):
    with StdlibTLSServer() as server:
        context = make_client_context()
        protocol = EOFClient(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=1e20,
            )

        with pytest.raises(ValueError):
            loop.run_until_complete(main())
