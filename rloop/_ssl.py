import os
import ssl
import weakref

from ._rloop import SSLContextCapture, _make_tls_config


_VERIFY_NONE = 0
_VERIFY_OPTIONAL = 1
_VERIFY_REQUIRED = 2


def _capture_roots(context, capture, capath=False):
    capture.refresh_roots(context.get_ca_certs(binary_form=True), capath)


def _check_roots(context, capture):
    capture.check_roots(context.get_ca_certs(binary_form=True))


def _check_default_ca_files(capture):
    paths = ssl.get_default_verify_paths()
    env_path = os.environ.get(paths.openssl_cafile_env) if paths.openssl_cafile_env else None
    candidates = {env_path} if env_path else {paths.cafile, paths.openssl_cafile}
    for path in candidates:
        if path is not None:
            capture.check_ca_file(os.fsdecode(path), True)


def _install_capture(context, capture):
    context_ref = weakref.ref(context)

    def get_context():
        current = context_ref()
        if current is None:
            raise RuntimeError('The SSLContext has been garbage collected')
        return current

    original_load_cert_chain = ssl.SSLContext.load_cert_chain

    def load_cert_chain(certfile, keyfile=None, password=None):
        current = get_context()
        certfile = os.fsdecode(certfile)
        keyfile = os.fsdecode(keyfile) if keyfile is not None else None
        original_load_cert_chain(current, certfile, keyfile, password)
        capture.load_cert_chain(certfile, keyfile)

    original_load_verify_locations = ssl.SSLContext.load_verify_locations

    def load_verify_locations(cafile=None, capath=None, cadata=None):
        current = get_context()
        cafile = os.fsdecode(cafile) if cafile is not None else None
        capath = os.fsdecode(capath) if capath is not None else None
        _check_roots(current, capture)
        try:
            original_load_verify_locations(current, cafile=cafile, capath=capath, cadata=cadata)
        finally:
            capture.check_cadata(cadata)
        if cafile is not None:
            capture.check_ca_file(cafile, False)
        _capture_roots(current, capture, capath is not None)

    original_set_default_verify_paths = ssl.SSLContext.set_default_verify_paths

    def set_default_verify_paths():
        current = get_context()
        _check_roots(current, capture)
        original_set_default_verify_paths(current)
        _check_default_ca_files(capture)
        _capture_roots(current, capture)

    original_set_alpn_protocols = ssl.SSLContext.set_alpn_protocols

    def set_alpn_protocols(alpn_protocols):
        current = get_context()
        captured = []

        def recording_protocols():
            for protocol in alpn_protocols:
                captured.append(protocol)
                yield protocol

        original_set_alpn_protocols(current, recording_protocols())
        captured = tuple(
            protocol.encode('ascii') if isinstance(protocol, str) else bytes(protocol) for protocol in captured
        )
        capture.set_alpn_protocols(captured)

    context.load_cert_chain = load_cert_chain
    context.load_verify_locations = load_verify_locations
    context.set_default_verify_paths = set_default_verify_paths
    context.set_alpn_protocols = set_alpn_protocols

    custom_methods = {
        'load_cert_chain',
        'load_verify_locations',
        'set_default_verify_paths',
        'load_default_certs',
        'set_alpn_protocols',
    }
    safe_methods = {
        'cert_store_stats',
        'get_ca_certs',
        'get_ciphers',
        'session_stats',
        'sslobject_class',
        'sslsocket_class',
        'wrap_bio',
        'wrap_socket',
    }
    for name in dir(ssl.SSLContext):
        if name.startswith('_') or name in custom_methods or name in safe_methods:
            continue
        original = getattr(ssl.SSLContext, name)
        if not callable(original):
            continue

        def unsupported_method(*args, __original=original, __name=name, **kwargs):
            current = get_context()
            result = __original(current, *args, **kwargs)
            capture.mark_unsupported(__name)
            return result

        setattr(context, name, unsupported_method)


def create_ssl_context(protocol):
    if protocol not in (ssl.PROTOCOL_TLS_CLIENT, ssl.PROTOCOL_TLS_SERVER):
        raise ValueError('protocol must be PROTOCOL_TLS_CLIENT or PROTOCOL_TLS_SERVER')
    context = ssl.SSLContext(protocol)
    capture = SSLContextCapture(protocol == ssl.PROTOCOL_TLS_SERVER, int(context.options))
    context._rloop_capture = capture
    _install_capture(context, capture)
    return context


def _version_enabled(minimum, maximum, version):
    lower = int(ssl.TLSVersion.TLSv1_2) if minimum == int(ssl.TLSVersion.MINIMUM_SUPPORTED) else minimum
    upper = int(ssl.TLSVersion.TLSv1_3) if maximum == int(ssl.TLSVersion.MAXIMUM_SUPPORTED) else maximum
    return lower <= int(version) <= upper


def _snapshot(context, server_side=None):
    capture = getattr(context, '_rloop_capture', None)
    if not isinstance(capture, SSLContextCapture):
        raise TypeError('ssl must be an SSLContext created by rloop.create_ssl_context')

    is_server = context.protocol == ssl.PROTOCOL_TLS_SERVER
    if context.protocol not in (ssl.PROTOCOL_TLS_CLIENT, ssl.PROTOCOL_TLS_SERVER):
        raise TypeError('unsupported SSLContext protocol')
    if server_side is not None and bool(server_side) != is_server:
        raise ValueError('SSLContext protocol does not match the TLS operation')

    options = int(context.options)
    allowed_option_changes = int(ssl.OP_NO_TLSv1_2) | int(ssl.OP_NO_TLSv1_3)
    for name in (
        'OP_NO_COMPRESSION',
        'OP_NO_SSLv2',
        'OP_NO_SSLv3',
        'OP_NO_TLSv1',
        'OP_NO_TLSv1_1',
        'OP_NO_RENEGOTIATION',
    ):
        allowed_option_changes |= int(getattr(ssl, name, 0))
    if (options ^ int(capture.initial_options)) & ~allowed_option_changes:
        raise NotImplementedError('this SSLContext options configuration is not supported by rloop TLS')

    minimum = int(context.minimum_version)
    maximum = int(context.maximum_version)
    tls12_version = int(ssl.TLSVersion.TLSv1_2)
    tls13_version = int(ssl.TLSVersion.TLSv1_3)
    if (
        minimum not in {int(ssl.TLSVersion.MINIMUM_SUPPORTED), tls12_version, tls13_version} and minimum < tls12_version
    ) or (maximum != int(ssl.TLSVersion.MAXIMUM_SUPPORTED) and maximum < tls12_version):
        raise NotImplementedError('SSLContext protocol versions below TLS 1.2 are not supported')

    tls12 = _version_enabled(minimum, maximum, tls12_version) and not options & int(ssl.OP_NO_TLSv1_2)
    tls13 = _version_enabled(minimum, maximum, tls13_version) and not options & int(ssl.OP_NO_TLSv1_3)
    if not tls12 and not tls13:
        raise NotImplementedError('the SSLContext does not enable TLS 1.2 or TLS 1.3')

    allowed_verify_flags = int(getattr(ssl, 'VERIFY_X509_TRUSTED_FIRST', 0))
    if int(context.verify_flags) & ~allowed_verify_flags:
        raise NotImplementedError('SSLContext verify flags are not supported by rloop TLS')
    if context.sni_callback is not None:
        raise NotImplementedError('SSLContext SNI callbacks are not supported by rloop TLS')
    if context.post_handshake_auth:
        raise NotImplementedError('post-handshake authentication is not supported by rloop TLS')
    if getattr(context, 'keylog_filename', None):
        raise NotImplementedError('SSLContext key logging is not supported by rloop TLS')
    if is_server and int(context.num_tickets) != 2:
        raise NotImplementedError('this SSLContext ticket configuration is not supported by rloop TLS')

    stats = context.cert_store_stats()
    if stats.get('crl', 0):
        raise NotImplementedError('certificate revocation lists are not supported by rloop TLS')

    verify_mode = int(context.verify_mode)
    if verify_mode == int(ssl.CERT_NONE):
        verification = _VERIFY_NONE
    elif verify_mode == int(ssl.CERT_OPTIONAL):
        verification = _VERIFY_OPTIONAL
    elif verify_mode == int(ssl.CERT_REQUIRED):
        verification = _VERIFY_REQUIRED
    else:
        raise ValueError('unknown SSLContext verify_mode')

    current_roots = context.get_ca_certs(binary_form=True)
    return _make_tls_config(
        capture,
        is_server,
        tls12,
        tls13,
        verification,
        bool(context.check_hostname),
        int(stats.get('x509', 0)),
        current_roots,
    )
