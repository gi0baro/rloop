import asyncio
import socket
import ssl
import threading
from pathlib import Path

import pytest

import rloop


CERTS = Path(__file__).parent / 'certs'


def make_server_context(version=None):
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')
    if version is not None:
        context.minimum_version = version
        context.maximum_version = version
    return context


class ServerProtocol(asyncio.Protocol):
    def __init__(self, loop):
        self.loop = loop
        self.events = []
        self.made = loop.create_future()
        self.closed = loop.create_future()

    def connection_made(self, transport):
        self.transport = transport
        self.events.append('made')
        if not self.made.done():
            self.made.set_result(None)

    def data_received(self, data):
        self.events.append(('data', data))
        self.transport.write(data)

    def connection_lost(self, exc):
        self.events.append(('lost', exc))
        if not self.closed.done():
            self.closed.set_result(exc)


def stdlib_client(port, version, payload=b'hello'):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
    context.minimum_version = version
    context.maximum_version = version
    with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
        with context.wrap_socket(raw, server_hostname='localhost') as tls:
            tls.sendall(payload)
            received = bytearray()
            while len(received) < len(payload):
                chunk = tls.recv(len(payload) - len(received))
                if not chunk:
                    break
                received.extend(chunk)
            assert bytes(received) == payload


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_tls_server_echo(loop, version):
    protocols = []

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    async def main():
        server = await loop.create_server(
            factory,
            '127.0.0.1',
            0,
            ssl=make_server_context(version),
            ssl_handshake_timeout=2,
            ssl_shutdown_timeout=2,
        )
        try:
            port = server.sockets[0].getsockname()[1]
            await asyncio.wait_for(loop.run_in_executor(None, stdlib_client, port, version), 5)
            await asyncio.wait_for(protocols[0].made, 2)
            assert protocols[0].events[0] == 'made'
            assert ('data', b'hello') in protocols[0].events
        finally:
            server.close()

    loop.run_until_complete(main())


@pytest.mark.parametrize('value', [True, False])
def test_tls_server_rejects_boolean_ssl(loop, value):
    with pytest.raises(TypeError):
        loop.run_until_complete(loop.create_server(lambda: ServerProtocol(loop), '127.0.0.1', 0, ssl=value))


def test_tls_server_rejects_uncaptured_context_before_bind(loop):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')

    with pytest.raises(TypeError, match='create_ssl_context'):
        loop.run_until_complete(loop.create_server(lambda: ServerProtocol(loop), '127.0.0.1', 0, ssl=context))


def test_tls_server_start_serving_is_idempotent(loop):
    protocols = []

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    async def main():
        server = await loop.create_server(
            factory,
            '127.0.0.1',
            0,
            ssl=make_server_context(),
            start_serving=False,
        )
        try:
            assert not server.is_serving()
            await server.start_serving()
            await server.start_serving()
            assert server.is_serving()
            port = server.sockets[0].getsockname()[1]
            await asyncio.wait_for(loop.run_in_executor(None, stdlib_client, port, ssl.TLSVersion.TLSv1_3), 5)
        finally:
            server.close()
        with pytest.raises(RuntimeError):
            await server.start_serving()

    loop.run_until_complete(main())


def raw_client(port, payload=None):
    with socket.create_connection(('127.0.0.1', port), timeout=3) as sock:
        sock.settimeout(3)
        if payload is not None:
            sock.sendall(payload)
        try:
            return sock.recv(1)
        except socket.timeout:
            return 'timeout'
        except (OSError, ssl.SSLError):
            return None


async def wait_for_thread_event(event):
    while not event.is_set():
        await asyncio.sleep(0)


def test_tls_server_failed_handshake_is_silent_and_recovers(loop):
    protocols = []

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    async def main():
        server = await loop.create_server(
            factory,
            '127.0.0.1',
            0,
            ssl=make_server_context(),
            ssl_handshake_timeout=0.1,
        )
        try:
            port = server.sockets[0].getsockname()[1]
            await asyncio.wait_for(loop.run_in_executor(None, raw_client, port, b'not tls'), 3)
            await asyncio.wait_for(loop.run_in_executor(None, stdlib_client, port, ssl.TLSVersion.TLSv1_3), 5)
            assert protocols[0].events == []
        finally:
            server.close()

    loop.run_until_complete(main())


def test_tls_server_close_clients_graceful(loop):
    connected = threading.Event()
    release = threading.Event()
    received = []
    protocols = []

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    def client(port):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
        with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
            with context.wrap_socket(raw, server_hostname='localhost') as tls:
                tls.sendall(b'hello')
                assert tls.recv(5) == b'hello'
                connected.set()
                release.wait(3)
                try:
                    received.append(tls.recv(1))
                except (OSError, ssl.SSLError):
                    received.append(None)

    async def main():
        server = await loop.create_server(factory, '127.0.0.1', 0, ssl=make_server_context())
        try:
            port = server.sockets[0].getsockname()[1]
            client_future = loop.run_in_executor(None, client, port)
            await asyncio.wait_for(wait_for_thread_event(connected), 2)
            server.close_clients()
            release.set()
            await asyncio.wait_for(client_future, 3)
            await asyncio.wait_for(protocols[0].closed, 2)
            assert received == [b'']
        finally:
            release.set()
            server.close()

    loop.run_until_complete(main())


def test_tls_server_abort_clients_during_handshake(loop):
    protocols = []
    accepted = threading.Event()

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        accepted.set()
        return protocol

    async def main():
        server = await loop.create_server(
            factory,
            '127.0.0.1',
            0,
            ssl=make_server_context(),
            ssl_handshake_timeout=5,
        )
        try:
            port = server.sockets[0].getsockname()[1]
            client = loop.run_in_executor(None, raw_client, port)
            await asyncio.wait_for(wait_for_thread_event(accepted), 2)
            server.abort_clients()
            result = await asyncio.wait_for(client, 4)
            assert result in (b'', None)
            assert protocols[0].events == []
        finally:
            server.close()

    loop.run_until_complete(main())


def test_tls_server_connection_made_error_is_reported_and_recovers(loop):
    error = RuntimeError('server connection_made failed')
    protocols = []
    errors = []

    class RaisingProtocol(ServerProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            raise error

    def factory():
        protocol = RaisingProtocol(loop) if not protocols else ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    def quiet_client(port):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
        try:
            with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
                with context.wrap_socket(raw, server_hostname='localhost') as tls:
                    tls.sendall(b'hello')
                    tls.recv(1)
        except (OSError, ssl.SSLError):
            pass

    async def main():
        loop.set_exception_handler(lambda context: errors.append(context))
        server = await loop.create_server(factory, '127.0.0.1', 0, ssl=make_server_context())
        try:
            port = server.sockets[0].getsockname()[1]
            await asyncio.wait_for(loop.run_in_executor(None, quiet_client, port), 3)

            async def wait_for_error():
                while not errors:
                    await asyncio.sleep(0)

            await asyncio.wait_for(wait_for_error(), 2)
            assert any(context.get('message') == 'protocol.connection_made() failed' for context in errors)
            assert protocols[0].events[0] == 'made'
            assert protocols[0].events[1][0] == 'lost'
            assert protocols[0].events[1][1] is error
            await asyncio.wait_for(loop.run_in_executor(None, stdlib_client, port, ssl.TLSVersion.TLSv1_3), 5)
        finally:
            server.close()

    loop.run_until_complete(main())


def test_tls_server_rejects_wrapped_socket_before_detach(loop):
    context = make_server_context()
    raw = socket.socket()
    wrapped = context.wrap_socket(raw, server_side=True, do_handshake_on_connect=False)
    try:
        with pytest.raises(ValueError, match='wrapped SSLSocket'):
            loop.run_until_complete(loop.create_server(lambda: ServerProtocol(loop), sock=wrapped, ssl=context))
        assert wrapped.fileno() != -1
    finally:
        wrapped.close()


def test_tls_server_rejects_non_inet_socket_and_leaves_caller_socket_open(loop):
    context = make_server_context()
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        with pytest.raises(ValueError, match='INET'):
            loop.run_until_complete(loop.create_server(lambda: ServerProtocol(loop), sock=sock, ssl=context))
        assert sock.fileno() != -1
    finally:
        sock.close()


def test_tls_server_rejects_unrepresentable_timeout_before_detach(loop):
    context = make_server_context()
    sock = socket.socket()
    sock.bind(('127.0.0.1', 0))
    try:
        with pytest.raises(ValueError, match='too large'):
            loop.run_until_complete(
                loop.create_server(
                    lambda: ServerProtocol(loop),
                    sock=sock,
                    ssl=context,
                    ssl_shutdown_timeout=1e20,
                )
            )
        assert sock.fileno() != -1
    finally:
        sock.close()


def test_tls_server_handshake_timeout_recovers(loop):
    protocols = []

    def factory():
        protocol = ServerProtocol(loop)
        protocols.append(protocol)
        return protocol

    async def main():
        server = await loop.create_server(
            factory,
            '127.0.0.1',
            0,
            ssl=make_server_context(),
            ssl_handshake_timeout=0.05,
        )
        try:
            port = server.sockets[0].getsockname()[1]
            await asyncio.wait_for(loop.run_in_executor(None, raw_client, port), 3)
            await asyncio.wait_for(loop.run_in_executor(None, stdlib_client, port, ssl.TLSVersion.TLSv1_3), 5)
            assert protocols[0].events == []
        finally:
            server.close()

    loop.run_until_complete(main())


def test_tls_server_preserves_caller_reader_on_preflight_failure(loop):
    context = make_server_context()
    sock = socket.socket()
    sock.bind(('127.0.0.1', 0))
    fd = sock.fileno()
    loop.add_reader(fd, lambda: None)
    try:
        with pytest.raises(RuntimeError):
            loop.run_until_complete(loop.create_server(lambda: ServerProtocol(loop), sock=sock, ssl=context))
        assert sock.fileno() != -1
        assert loop.remove_reader(fd)
    finally:
        loop.remove_reader(fd)
        sock.close()


def test_tls_server_deferred_listener_reserves_fd(loop):
    async def main():
        server = await loop.create_server(
            lambda: ServerProtocol(loop),
            '127.0.0.1',
            0,
            ssl=make_server_context(),
            start_serving=False,
        )
        try:
            fd = server.sockets[0].fileno()
            with pytest.raises(RuntimeError):
                loop.add_reader(fd, lambda: None)
            assert not loop.remove_reader(fd)
        finally:
            server.close()
        assert not server.is_serving()

    loop.run_until_complete(main())
