import shutil
import ssl
from pathlib import Path

import pytest

import rloop
from rloop._ssl import _snapshot


CERTS = Path(__file__).parent / 'certs'


def make_server_context():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'leaf-key.pem')
    return context


def test_create_ssl_context_returns_stdlib_context():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)

    assert type(context) is ssl.SSLContext
    assert isinstance(context, ssl.SSLContext)


def test_server_snapshot_captures_certificate_key_and_alpn():
    context = make_server_context()
    context.set_alpn_protocols(['h2', 'http/1.1'])

    config = _snapshot(context)

    assert config.alpn_protocols() == [b'h2', b'http/1.1']


def test_client_snapshot_captures_roots_and_generator_alpn():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')
    context.set_alpn_protocols(protocol for protocol in ['h2'])

    config = _snapshot(context)

    assert config.alpn_protocols() == [b'h2']


def test_snapshot_uses_captured_material_after_source_files_are_removed(tmp_path):
    cert = tmp_path / 'cert.pem'
    key = tmp_path / 'key.pem'
    shutil.copy(CERTS / 'leaf-cert.pem', cert)
    shutil.copy(CERTS / 'leaf-key.pem', key)
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    cert.unlink()
    key.unlink()

    assert _snapshot(context) is not None


def test_failed_load_leaves_existing_capture_usable():
    context = make_server_context()

    with pytest.raises(OSError):
        context.load_verify_locations(cafile=CERTS / 'missing.pem')

    assert _snapshot(context) is not None


def test_uncaptured_context_is_rejected():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)

    with pytest.raises(TypeError, match='create_ssl_context'):
        _snapshot(context)


def test_unsupported_mutator_is_rejected_at_snapshot():
    context = make_server_context()
    context.set_ciphers('DEFAULT')

    with pytest.raises(NotImplementedError, match='set_ciphers'):
        _snapshot(context)


def test_failed_unsupported_mutator_does_not_poison_capture():
    context = make_server_context()

    with pytest.raises(ssl.SSLError):
        context.set_ciphers('not-a-cipher-suite')

    assert _snapshot(context) is not None


def test_encrypted_key_is_rejected_without_a_second_password_callback():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    passwords = []

    def password():
        passwords.append(None)
        return b'test'

    context.load_cert_chain(CERTS / 'leaf-cert.pem', CERTS / 'encrypted-key.pem', password=password)

    assert len(passwords) == 1
    with pytest.raises(NotImplementedError, match='encrypted private keys'):
        _snapshot(context)


def test_incompatible_version_range_is_rejected():
    context = make_server_context()
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.maximum_version = ssl.TLSVersion.TLSv1_2

    with pytest.raises(NotImplementedError):
        _snapshot(context)


def test_bytes_paths_are_accepted_and_resolved_once():
    class PathLike:
        def __init__(self, path):
            self.path = path
            self.calls = 0

        def __fspath__(self):
            self.calls += 1
            return str(self.path)

    cert = PathLike(CERTS / 'leaf-cert.pem')
    key = PathLike(CERTS / 'leaf-key.pem')
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(str(cert.path).encode(), str(key.path).encode())
    assert _snapshot(context) is not None

    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    assert _snapshot(context) is not None
    assert cert.calls == 1
    assert key.calls == 1


def test_alpn_keyword_and_failed_replacement():
    context = make_server_context()
    context.set_alpn_protocols(alpn_protocols=['h2'])

    with pytest.raises(ssl.SSLError):
        context.set_alpn_protocols([''])

    assert _snapshot(context).alpn_protocols() == [b'h2']


@pytest.mark.parametrize('container', [bytes, bytearray, memoryview])
def test_der_cadata_is_captured(container):
    der = ssl.PEM_cert_to_DER_cert((CERTS / 'ca-cert.pem').read_text())
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cadata=container(der))

    assert _snapshot(context) is not None


def test_explicit_capath_is_rejected(tmp_path):
    (tmp_path / 'unrelated.pem').write_text((CERTS / 'ca-cert.pem').read_text())
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(capath=tmp_path)

    with pytest.raises(NotImplementedError, match='capath'):
        _snapshot(context)


def test_default_roots_ignore_unrelated_capath_files(tmp_path, monkeypatch):
    capath = tmp_path / 'capath'
    capath.mkdir()
    (capath / 'unrelated.pem').write_text('-----BEGIN CERTIFICATE-----\nnot a certificate\n-----END CERTIFICATE-----\n')
    monkeypatch.setenv('SSL_CERT_FILE', str(CERTS / 'ca-cert.pem'))
    monkeypatch.setenv('SSL_CERT_DIR', str(capath))
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)

    context.load_default_certs()

    assert _snapshot(context) is not None


def test_distrusted_ca_file_is_rejected():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=CERTS / 'reject-ca.pem')

    with pytest.raises(NotImplementedError, match='trusted certificates'):
        _snapshot(context)


def test_distrusted_cadata_is_rejected():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)

    with pytest.raises(ssl.SSLError):
        context.load_verify_locations(cadata=(CERTS / 'reject-ca.pem').read_text())
    with pytest.raises(NotImplementedError, match='trusted certificates'):
        _snapshot(context)


def test_distrusted_default_ca_file_is_rejected(tmp_path, monkeypatch):
    monkeypatch.setenv('SSL_CERT_FILE', str(CERTS / 'reject-ca.pem'))
    monkeypatch.setenv('SSL_CERT_DIR', str(tmp_path))
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_default_certs()

    with pytest.raises(NotImplementedError, match='trusted certificates'):
        _snapshot(context)


def test_unbound_trust_load_cannot_be_legitimised():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    ssl.SSLContext.load_verify_locations(context, cafile=CERTS / 'ca-cert.pem')
    context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')

    with pytest.raises(NotImplementedError, match='changed outside'):
        _snapshot(context)


def test_unbound_trust_load_is_rejected_without_a_later_bound_load():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    ssl.SSLContext.load_verify_locations(context, cafile=CERTS / 'ca-cert.pem')

    with pytest.raises(NotImplementedError, match='changed outside'):
        _snapshot(context)


def test_non_ca_trust_certificate_is_rejected():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=CERTS / 'leaf-cert.pem')

    with pytest.raises(NotImplementedError, match='cannot represent'):
        _snapshot(context)


def test_non_regular_default_ca_file_is_rejected(monkeypatch):
    monkeypatch.setenv('SSL_CERT_FILE', '/dev/null')
    monkeypatch.setenv('SSL_CERT_DIR', '/dev/null')
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    context.load_default_certs()

    with pytest.raises(NotImplementedError, match='regular file'):
        _snapshot(context)


def test_partial_load_cannot_be_legitimised_by_a_later_bound_load():
    context = rloop.create_ssl_context(ssl.PROTOCOL_TLS_CLIENT)
    with pytest.raises(OSError):
        context.load_verify_locations(
            cafile=CERTS / 'missing.pem',
            cadata=(CERTS / 'ca-cert.pem').read_text(),
        )

    context.load_verify_locations(cafile=CERTS / 'ca-cert.pem')

    with pytest.raises(NotImplementedError, match='changed outside'):
        _snapshot(context)
