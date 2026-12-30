import asyncio
import socket
import ssl
import threading
from asyncio.streams import StreamReader, StreamReaderProtocol
from pathlib import Path

import pytest

from .test_tls_conn import ClientProtocol, make_client_context
from .test_tls_server import ServerProtocol, make_server_context, wait_for_thread_event


CERTS = Path(__file__).parent / 'certs'


class UpgradeServer:
    def __init__(self, version=None, allow_errors=False):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')
        if version is not None:
            self.context.minimum_version = version
            self.context.maximum_version = version
        self.listener = socket.socket()
        self.listener.bind(('127.0.0.1', 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.errors = []
        self.allow_errors = allow_errors
        self.thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *args):
        self.listener.close()
        self.thread.join(4)
        assert not self.thread.is_alive()
        assert self.allow_errors or not self.errors

    def _serve(self):
        try:
            conn, _ = self.listener.accept()
            conn.settimeout(3)
            with self.context.wrap_socket(conn, server_side=True) as tls:
                tls.sendall(b'hello')
                assert tls.recv(5) == b'hello'
        except BaseException as exc:
            self.errors.append(exc)
        finally:
            self.listener.close()


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
@pytest.mark.parametrize('method', ['close', 'abort'])
def test_start_tls_client_upgrade(loop, version, method):
    with UpgradeServer(version) as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(lambda: protocol, '127.0.0.1', server.port)
            old_transport = transport
            context = make_client_context(version)
            transport = await loop.start_tls(
                transport,
                protocol,
                context,
                server_hostname='localhost',
                ssl_handshake_timeout=2,
                ssl_shutdown_timeout=2,
            )
            assert protocol.events.count('made') == 1
            assert await asyncio.wait_for(protocol.data_event, 3) == b'hello'
            with pytest.raises(RuntimeError, match='Cannot write after EOF'):
                old_transport.write(b'plaintext')
            transport.write(b'hello')
            getattr(old_transport, method)()
            await asyncio.wait_for(protocol.closed_event, 2)

        loop.run_until_complete(main())


def test_start_tls_server_upgrade(loop):
    protocols = []
    allow_send = threading.Event()

    class UpgradeProtocol(ServerProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)
            self.old_transport = transport

            async def upgrade():
                new_transport = await loop.start_tls(
                    transport,
                    self,
                    make_server_context(),
                    server_side=True,
                    ssl_handshake_timeout=2,
                    ssl_shutdown_timeout=2,
                )
                self.upgraded = new_transport
                self.transport = new_transport
                allow_send.set()

            self.upgrade_task = loop.create_task(upgrade())

    def factory():
        protocol = UpgradeProtocol(loop)
        protocols.append(protocol)
        return protocol

    def client_main(port):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
        with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
            with context.wrap_socket(raw, server_hostname='localhost') as tls:
                allow_send.wait(3)
                tls.sendall(b'hello')
                assert tls.recv(5) == b'hello'

    async def main():
        server = await loop.create_server(factory, '127.0.0.1', 0)
        try:
            port = server.sockets[0].getsockname()[1]
            client = loop.run_in_executor(None, client_main, port)
            await asyncio.wait_for(client, 5)
            await asyncio.wait_for(protocols[0].upgrade_task, 3)
            assert protocols[0].events.count('made') == 1
            assert ('data', b'hello') in protocols[0].events
            with pytest.raises(RuntimeError, match='Cannot write after EOF'):
                protocols[0].old_transport.write(b'plaintext')
            protocols[0].upgraded.abort()
            server.close()
        finally:
            server.close()

    loop.run_until_complete(main())


class PendingWriteServer:
    def __init__(self, marker, plain_size):
        self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')
        self.context.minimum_version = ssl.TLSVersion.TLSv1_3
        self.context.maximum_version = ssl.TLSVersion.TLSv1_3
        self.marker = marker
        self.plain_size = plain_size
        self.listener = socket.socket()
        self.listener.bind(('127.0.0.1', 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.allow_read = threading.Event()
        self.received = bytearray()
        self.errors = []
        self.thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *args):
        self.allow_read.set()
        self.listener.close()
        self.thread.join(10)
        assert not self.thread.is_alive()
        assert not self.errors

    def _serve(self):
        try:
            conn, _ = self.listener.accept()
            conn.settimeout(10)
            conn.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
            self.allow_read.wait(5)
            while len(self.received) < self.plain_size:
                chunk = conn.recv(min(65_536, self.plain_size - len(self.received)))
                if not chunk:
                    raise RuntimeError('EOF before plain marker')
                self.received.extend(chunk)
            assert self.received.endswith(self.marker)
            with self.context.wrap_socket(conn, server_side=True) as tls:
                tls.sendall(b'ok')
        except BaseException as exc:
            self.errors.append(exc)
        finally:
            self.listener.close()


def test_start_tls_preserves_pending_plain_write_order(loop):
    marker = b'END_PLAIN'
    payload = b'P' * (2 * 1024 * 1024) + marker
    with PendingWriteServer(marker, len(payload)) as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(lambda: protocol, '127.0.0.1', server.port)
            old_transport = transport
            transport.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            transport.set_write_buffer_limits(high=1024, low=256)
            transport.write(payload)
            assert transport.get_write_buffer_size() > 0
            server.allow_read.set()
            transport = await loop.start_tls(
                transport,
                protocol,
                make_client_context(ssl.TLSVersion.TLSv1_3),
                server_hostname='localhost',
                ssl_handshake_timeout=5,
                ssl_shutdown_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 10) == b'ok'
            assert bytes(server.received) == payload
            with pytest.raises(RuntimeError, match='Cannot write after EOF'):
                old_transport.write(b'plaintext')
            transport.abort()

        loop.run_until_complete(main())


def test_start_tls_stream_reader_preread(loop):
    allow_send = threading.Event()
    state = {}

    def client_main(port):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
        with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
            with context.wrap_socket(raw, server_hostname='localhost') as tls:
                allow_send.wait(3)
                tls.sendall(b'hello')
                assert tls.recv(5) == b'hello'

    async def main():
        reader = StreamReader(loop=loop)

        def client_connected(stream_reader, writer):
            async def echo():
                data = await stream_reader.readexactly(5)
                writer.write(data)
                await writer.drain()

            async def upgrade():
                while not stream_reader._buffer:
                    await asyncio.sleep(0)
                state['buffered'] = bytes(stream_reader._buffer)
                await writer.start_tls(
                    make_server_context(),
                    ssl_handshake_timeout=2,
                    ssl_shutdown_timeout=2,
                )
                state['cleared'] = not stream_reader._buffer
                allow_send.set()

            state['echo_task'] = loop.create_task(echo())
            state['upgrade_task'] = loop.create_task(upgrade())

        def factory():
            return StreamReaderProtocol(reader, client_connected, loop=loop)

        server = await loop.create_server(factory, '127.0.0.1', 0)
        try:
            port = server.sockets[0].getsockname()[1]
            client = loop.run_in_executor(None, client_main, port)
            await asyncio.wait_for(client, 5)
            await asyncio.wait_for(state['upgrade_task'], 3)
            await asyncio.wait_for(state['echo_task'], 3)
            assert state['buffered']
            assert state['cleared']
        finally:
            server.close()

    loop.run_until_complete(main())


@pytest.mark.parametrize('operation', ['close_clients', 'abort_clients', 'close'])
def test_start_tls_server_client_management(loop, operation):
    allow_send = threading.Event()
    connected = threading.Event()
    release = threading.Event()
    protocols = []

    class UpgradeProtocol(ServerProtocol):
        def connection_made(self, transport):
            super().connection_made(transport)

            async def upgrade():
                new_transport = await loop.start_tls(
                    transport,
                    self,
                    make_server_context(),
                    server_side=True,
                    ssl_handshake_timeout=2,
                    ssl_shutdown_timeout=2,
                )
                self.transport = new_transport
                allow_send.set()

            self.upgrade_task = loop.create_task(upgrade())

    def factory():
        protocol = UpgradeProtocol(loop)
        protocols.append(protocol)
        return protocol

    def client_main(port):
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
        with socket.create_connection(('127.0.0.1', port), timeout=3) as raw:
            with context.wrap_socket(raw, server_hostname='localhost') as tls:
                allow_send.wait(3)
                tls.sendall(b'hello')
                assert tls.recv(5) == b'hello'
                connected.set()
                release.wait(3)
                try:
                    tls.recv(1)
                except (OSError, ssl.SSLError):
                    pass

    async def main():
        server = await loop.create_server(factory, '127.0.0.1', 0)
        try:
            port = server.sockets[0].getsockname()[1]
            client = loop.run_in_executor(None, client_main, port)
            await asyncio.wait_for(wait_for_thread_event(connected), 5)
            await asyncio.wait_for(protocols[0].upgrade_task, 3)
            getattr(server, operation)()
            release.set()
            await asyncio.wait_for(client, 5)
            await asyncio.wait_for(protocols[0].closed, 3)
            assert protocols[0].events.count('made') == 1
            assert sum(event[0] == 'lost' for event in protocols[0].events if isinstance(event, tuple)) == 1
        finally:
            release.set()
            server.close()

    loop.run_until_complete(main())


def test_start_tls_cancellation_during_handshake(loop):
    listener = socket.socket()
    listener.bind(('127.0.0.1', 0))
    listener.listen(1)
    port = listener.getsockname()[1]
    accepted = threading.Event()
    client_hello = threading.Event()
    peer_closed = threading.Event()

    def serve():
        conn, _ = listener.accept()
        accepted.set()
        conn.settimeout(3)
        try:
            data = conn.recv(4096)
            if data:
                client_hello.set()
                while conn.recv(4096):
                    pass
            peer_closed.set()
        except OSError:
            peer_closed.set()
        finally:
            conn.close()
            listener.close()

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    protocol = ClientProtocol(loop)

    async def main():
        transport, _ = await loop.create_connection(lambda: protocol, '127.0.0.1', port)
        old_transport = transport
        task = asyncio.ensure_future(
            loop.start_tls(
                transport,
                protocol,
                make_client_context(),
                server_hostname='localhost',
                ssl_handshake_timeout=5,
            )
        )

        async def wait_for_detach():
            while old_transport.get_extra_info('socket').fileno() != -1:
                await asyncio.sleep(0)

        await asyncio.wait_for(wait_for_detach(), 2)
        await asyncio.wait_for(wait_for_thread_event(accepted), 2)
        await asyncio.wait_for(wait_for_thread_event(client_hello), 2)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        await asyncio.wait_for(protocol.closed_event, 2)
        assert protocol.events.count('made') == 1
        assert sum(event[0] == 'lost' for event in protocol.events if isinstance(event, tuple)) == 1
        assert peer_closed.wait(2)

    try:
        loop.run_until_complete(main())
    finally:
        listener.close()
        thread.join(4)
    assert not thread.is_alive()


def test_start_tls_preflight_failure_preserves_plain_transport(loop):
    client_sock, server_sock = socket.socketpair()
    protocol = ClientProtocol(loop)

    async def main():
        transport, _ = await loop.create_connection(lambda: protocol, sock=client_sock)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        with pytest.raises(TypeError, match='create_ssl_context'):
            await loop.start_tls(
                transport,
                protocol,
                context,
                server_hostname='localhost',
            )
        transport.write(b'plain')
        assert await loop.run_in_executor(None, server_sock.recv, 5) == b'plain'
        transport.abort()

    try:
        loop.run_until_complete(main())
    finally:
        client_sock.close()
        server_sock.close()


def test_start_tls_handshake_failure_calls_connection_lost_once(loop):
    with UpgradeServer(allow_errors=True) as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(lambda: protocol, '127.0.0.1', server.port)
            with pytest.raises(ssl.SSLError):
                await loop.start_tls(
                    transport,
                    protocol,
                    make_client_context(cafile='other-ca-cert.pem'),
                    server_hostname='localhost',
                    ssl_handshake_timeout=2,
                )
            await asyncio.wait_for(protocol.closed_event, 2)
            assert protocol.events.count('made') == 1
            lost = [event for event in protocol.events if isinstance(event, tuple) and event[0] == 'lost']
            assert len(lost) == 1
            assert isinstance(lost[0][1], ssl.SSLError)

        loop.run_until_complete(main())
