import asyncio
import socket
import ssl

import pytest

import rloop
from rloop._ssl import _snapshot

from .test_start_tls import UpgradeServer
from .test_tls_conn import CERTS, ClientProtocol, StdlibTLSServer


def make_context(mode=ssl.CERT_REQUIRED, check_hostname=True, cafile='ca-cert.pem', version=None):
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    if cafile is not None:
        context.load_verify_locations(cafile=CERTS / cafile)
    context.check_hostname = check_hostname
    context.verify_mode = mode
    if version is not None:
        context.minimum_version = version
        context.maximum_version = version
    return context


class SniServer(StdlibTLSServer):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.sni_values = []
        self.context.sni_callback = self._sni_callback

    def _sni_callback(self, _sock, name, _context):
        self.sni_values.append(name)


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_chain_only_verifier_accepts_wrong_hostname(loop, version):
    with SniServer(version=version) as server:
        context = make_context(check_hostname=False, version=version)
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='wronghost',
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.abort()

        loop.run_until_complete(main())
        assert server.sni_values == ['wronghost']


def test_chain_only_verifier_rejects_untrusted_ca(loop):
    with StdlibTLSServer() as server:
        context = make_context(check_hostname=False, cafile='other-ca-cert.pem')
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='wronghost',
            )

        with pytest.raises(ssl.SSLCertVerificationError):
            loop.run_until_complete(main())
        assert protocol.events == []


@pytest.mark.parametrize('version', [ssl.TLSVersion.TLSv1_2, ssl.TLSVersion.TLSv1_3])
def test_cert_none_without_roots(loop, version):
    with StdlibTLSServer(version=version) as server:
        context = make_context(mode=ssl.CERT_NONE, check_hostname=False, cafile=None, version=version)
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='wronghost',
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.abort()

        loop.run_until_complete(main())


def test_empty_hostname_sends_no_sni(loop):
    with SniServer() as server:
        context = make_context(check_hostname=False)
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='',
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.abort()

        loop.run_until_complete(main())
        assert server.sni_values == [None]


def test_ssl_true_empty_hostname_uses_chain_verification(loop, tmp_path, monkeypatch):
    monkeypatch.setenv('SSL_CERT_FILE', str(CERTS / 'ca-cert.pem'))
    monkeypatch.setenv('SSL_CERT_DIR', str(tmp_path))
    with SniServer() as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=True,
                server_hostname='',
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.abort()

        loop.run_until_complete(main())
        assert server.sni_values == [None]


@pytest.mark.parametrize('check_hostname', [True, False])
def test_socket_only_none_is_rejected_without_detach(loop, check_hostname):
    context = make_context(check_hostname=check_hostname)
    protocol = ClientProtocol(loop)
    with socket.socket() as sock:
        with pytest.raises(ValueError, match='server_hostname'):
            loop.run_until_complete(loop.create_connection(lambda: protocol, sock=sock, ssl=context))
        assert sock.fileno() != -1


@pytest.mark.parametrize('check_hostname', [True, False])
def test_cert_optional_client_still_verifies_chain(loop, check_hostname):
    with StdlibTLSServer() as server:
        context = make_context(
            mode=ssl.CERT_OPTIONAL,
            check_hostname=check_hostname,
            cafile='other-ca-cert.pem',
        )
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=context,
                server_hostname='localhost' if check_hostname else 'wronghost',
            )

        with pytest.raises(ssl.SSLCertVerificationError):
            loop.run_until_complete(main())
        assert protocol.events == []


def test_ssl_true_empty_hostname_rejects_untrusted_ca(loop, tmp_path, monkeypatch):
    monkeypatch.setenv('SSL_CERT_FILE', str(CERTS / 'other-ca-cert.pem'))
    monkeypatch.setenv('SSL_CERT_DIR', str(tmp_path))
    with StdlibTLSServer() as server:
        protocol = ClientProtocol(loop)

        async def main():
            await loop.create_connection(
                lambda: protocol,
                '127.0.0.1',
                server.port,
                ssl=True,
                server_hostname='',
            )

        with pytest.raises(ssl.SSLCertVerificationError):
            loop.run_until_complete(main())
        assert protocol.events == []


def test_start_tls_allows_missing_hostname_when_check_disabled(loop):
    with UpgradeServer() as server:
        protocol = ClientProtocol(loop)

        async def main():
            transport, _ = await loop.create_connection(lambda: protocol, '127.0.0.1', server.port)
            transport = await loop.start_tls(
                transport,
                protocol,
                make_context(check_hostname=False),
                server_hostname=None,
                ssl_handshake_timeout=2,
            )
            assert await asyncio.wait_for(protocol.data_event, 2) == b'hello'
            transport.write(b'hello')
            transport.abort()

        loop.run_until_complete(main())


def test_start_tls_missing_hostname_preserves_plain_transport(loop):
    client_sock, server_sock = socket.socketpair()
    protocol = ClientProtocol(loop)

    async def main():
        transport, _ = await loop.create_connection(lambda: protocol, sock=client_sock)
        with pytest.raises(ValueError, match='check_hostname'):
            await loop.start_tls(
                transport,
                protocol,
                make_context(check_hostname=True),
                server_hostname=None,
            )
        transport.write(b'plain')
        assert await loop.run_in_executor(None, server_sock.recv, 5) == b'plain'
        transport.abort()

    try:
        loop.run_until_complete(main())
    finally:
        client_sock.close()
        server_sock.close()


def test_snapshot_accepts_client_verification_modes():
    assert _snapshot(make_context(mode=ssl.CERT_NONE, check_hostname=False, cafile=None)) is not None
    assert _snapshot(make_context(check_hostname=False)) is not None
    assert _snapshot(make_context(mode=ssl.CERT_OPTIONAL, check_hostname=False)) is not None
