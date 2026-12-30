use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use pyo3::{
    exceptions::{PyNotImplementedError, PyRuntimeError, PyTypeError, PyValueError},
    prelude::*,
    types::PyBytes,
};
use rustls::{
    ClientConfig, Connection, DigitallySignedStruct, Error, RootCertStore, ServerConfig, SignatureScheme,
    SupportedProtocolVersion,
    client::{
        ClientConnection,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{WebPkiSupportedAlgorithms, ring, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::{ParsedCertificate, ServerConnection, WebPkiClientVerifier},
};

const VERIFY_NONE: u8 = 0;
const VERIFY_OPTIONAL: u8 = 1;
const VERIFY_REQUIRED: u8 = 2;
const ENCRYPTED_PRIVATE_KEY_MARKER: &[u8] = b"-----BEGIN ENCRYPTED PRIVATE KEY-----";
const LEGACY_ENCRYPTED_PROC_MARKER: &[u8] = b"Proc-Type: 4,ENCRYPTED";
const LEGACY_ENCRYPTED_DEK_MARKER: &[u8] = b"DEK-Info:";
const TRUSTED_CERTIFICATE_MARKER: &[u8] = b"-----BEGIN TRUSTED CERTIFICATE-----";

#[derive(Debug)]
struct ChainOnlyVerifier {
    roots: Arc<RootCertStore>,
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for ChainOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.supported.all,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

#[derive(Debug)]
struct NoVerifyVerifier {
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for NoVerifyVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

struct CaptureState {
    server_side: bool,
    initial_options: u64,
    cert_chain: Option<Vec<CertificateDer<'static>>>,
    private_key: Option<PrivateKeyDer<'static>>,
    roots: Vec<CertificateDer<'static>>,
    alpn_protocols: Vec<Vec<u8>>,
    unsupported: Option<String>,
}

impl CaptureState {
    fn new(server_side: bool, initial_options: u64) -> Self {
        Self {
            server_side,
            initial_options,
            cert_chain: None,
            private_key: None,
            roots: Vec::new(),
            alpn_protocols: Vec::new(),
            unsupported: None,
        }
    }

    fn clone_state(&self) -> Self {
        Self {
            server_side: self.server_side,
            initial_options: self.initial_options,
            cert_chain: self.cert_chain.clone(),
            private_key: self.private_key.as_ref().map(PrivateKeyDer::clone_key),
            roots: self.roots.clone(),
            alpn_protocols: self.alpn_protocols.clone(),
            unsupported: self.unsupported.clone(),
        }
    }
}

fn set_unsupported(state: &mut CaptureState, reason: impl Into<String>) {
    if state.unsupported.is_none() {
        state.unsupported = Some(reason.into());
    }
}

fn parse_certificates(bytes: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certificates = CertificateDer::pem_slice_iter(bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("invalid certificate PEM: {err}"))?;
    if certificates.is_empty() {
        return Err("no certificates found in PEM data".into());
    }
    Ok(certificates)
}

fn is_encrypted_key(bytes: &[u8]) -> bool {
    [
        ENCRYPTED_PRIVATE_KEY_MARKER,
        LEGACY_ENCRYPTED_PROC_MARKER,
        LEGACY_ENCRYPTED_DEK_MARKER,
    ]
    .iter()
    .any(|marker| bytes.windows(marker.len()).any(|window| window == *marker))
}

fn has_trusted_certificate(bytes: &[u8]) -> bool {
    bytes
        .windows(TRUSTED_CERTIFICATE_MARKER.len())
        .any(|window| window == TRUSTED_CERTIFICATE_MARKER)
}

fn read_regular_file(path: &Path, default: bool) -> Result<Vec<u8>, String> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if default && err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("cannot inspect {}: {err}", path.display())),
    };
    if !metadata.is_file() {
        return Err(format!("path {} is not a regular file", path.display()));
    }
    fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))
}

fn roots_changed(roots: &[CertificateDer<'static>], current: &[CertificateDer<'static>]) -> bool {
    roots.len() != current.len() || current.iter().any(|certificate| !roots.contains(certificate))
}

fn certificates_from_py(py: Python, values: Vec<Py<PyAny>>) -> Result<Vec<CertificateDer<'static>>, String> {
    values
        .into_iter()
        .map(|value| {
            let bytes = value
                .bind(py)
                .cast::<PyBytes>()
                .map_err(|_| "CA certificates must be bytes".to_string())?
                .as_bytes()
                .to_vec();
            Ok(CertificateDer::from(bytes))
        })
        .collect()
}

#[pyclass(frozen, module = "rloop._rloop")]
pub(crate) struct SSLContextCapture {
    state: Mutex<CaptureState>,
}

#[pymethods]
impl SSLContextCapture {
    #[new]
    fn new(server_side: bool, initial_options: u64) -> Self {
        Self {
            state: Mutex::new(CaptureState::new(server_side, initial_options)),
        }
    }

    #[getter]
    fn initial_options(&self) -> u64 {
        self.state.lock().unwrap().initial_options
    }

    fn load_cert_chain(&self, certfile: PathBuf, keyfile: Option<PathBuf>) {
        let result: Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> = (|| {
            let cert_bytes = read_regular_file(&certfile, false)?;
            if has_trusted_certificate(&cert_bytes) {
                return Err("trusted certificates with distrust settings are not supported".into());
            }
            let cert_chain = parse_certificates(&cert_bytes)?;
            let key_path = keyfile.as_deref().unwrap_or(&certfile);
            let key_bytes = read_regular_file(key_path, false)?;
            if is_encrypted_key(&key_bytes) {
                return Err("encrypted private keys are not supported".into());
            }
            let mut keys = PrivateKeyDer::pem_slice_iter(&key_bytes);
            let key = keys
                .next()
                .ok_or_else(|| "no private key found in PEM data".to_string())?
                .map_err(|err| format!("invalid private key PEM: {err}"))?;
            if keys.next().is_some() {
                return Err("multiple private keys are not supported".into());
            }
            Ok((cert_chain, key))
        })();

        let mut state = self.state.lock().unwrap();
        match result {
            Ok((cert_chain, private_key)) if state.cert_chain.is_none() => {
                state.cert_chain = Some(cert_chain);
                state.private_key = Some(private_key);
            }
            Ok(_) => set_unsupported(&mut state, "multiple certificate chains are not supported"),
            Err(reason) => set_unsupported(&mut state, reason),
        }
    }

    fn check_roots(&self, py: Python, certificates: Vec<Py<PyAny>>) {
        let current = certificates_from_py(py, certificates);
        let mut state = self.state.lock().unwrap();
        match current {
            Ok(current) if roots_changed(&state.roots, &current) => {
                set_unsupported(
                    &mut state,
                    "the SSLContext trust store changed outside rloop's capture instrumentation",
                );
            }
            Ok(_) => {}
            Err(reason) => set_unsupported(&mut state, reason),
        }
    }

    fn check_ca_file(&self, path: PathBuf, default: bool) {
        let result: Result<(), String> = (|| {
            let bytes = read_regular_file(&path, default)?;
            if has_trusted_certificate(&bytes) {
                return Err("trusted certificates with distrust settings are not supported".into());
            }
            Ok(())
        })();
        if let Err(reason) = result {
            set_unsupported(&mut self.state.lock().unwrap(), reason);
        }
    }

    fn check_cadata(&self, py: Python, cadata: Option<Py<PyAny>>) {
        let Some(cadata) = cadata else {
            return;
        };
        if let Ok(text) = cadata.bind(py).extract::<String>()
            && has_trusted_certificate(text.as_bytes())
        {
            set_unsupported(
                &mut self.state.lock().unwrap(),
                "trusted certificates with distrust settings are not supported",
            );
        }
    }

    fn refresh_roots(&self, py: Python, certificates: Vec<Py<PyAny>>, capath: bool) {
        let result = certificates_from_py(py, certificates);
        let mut state = self.state.lock().unwrap();
        match result {
            Ok(certificates) => {
                state.roots = certificates;
                if capath {
                    set_unsupported(
                        &mut state,
                        "SSLContext capath directories are not supported; use cafile or cadata",
                    );
                }
            }
            Err(reason) => set_unsupported(&mut state, reason),
        }
    }

    fn set_alpn_protocols(&self, py: Python, protocols: Vec<Py<PyAny>>) {
        let result: Result<Vec<Vec<u8>>, String> = (|| {
            let mut captured = Vec::with_capacity(protocols.len());
            for protocol in protocols {
                let protocol = protocol.bind(py);
                let bytes = protocol
                    .cast::<PyBytes>()
                    .map_err(|_| "ALPN protocols must be bytes".to_string())?
                    .as_bytes()
                    .to_vec();
                if bytes.is_empty() || bytes.len() > 255 {
                    return Err("ALPN protocols must be 1 to 255 bytes".into());
                }
                captured.push(bytes);
            }
            Ok(captured)
        })();

        let mut state = self.state.lock().unwrap();
        match result {
            Ok(protocols) => state.alpn_protocols = protocols,
            Err(reason) => set_unsupported(&mut state, reason),
        }
    }

    fn mark_unsupported(&self, name: String) {
        let mut state = self.state.lock().unwrap();
        set_unsupported(&mut state, format!("SSLContext.{name} is not supported by rloop TLS"));
    }
}

pub(crate) enum TLSConfigKind {
    Client {
        config: Arc<ClientConfig>,
        check_hostname: bool,
    },
    Server(Arc<ServerConfig>),
}

#[pyclass(frozen, module = "rloop._rloop")]
pub(crate) struct TLSConfig {
    pub(crate) kind: TLSConfigKind,
}

impl TLSConfig {
    pub(crate) fn make_client_connection(&self, server_hostname: Option<String>) -> PyResult<Connection> {
        match &self.kind {
            TLSConfigKind::Client { config, check_hostname } => {
                let server_name = match server_hostname {
                    Some(name) => ServerName::try_from(name).map_err(|err| PyValueError::new_err(err.to_string()))?,
                    None if !*check_hostname => {
                        ServerName::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED).into())
                    }
                    None => {
                        return Err(PyValueError::new_err("check_hostname requires server_hostname"));
                    }
                };
                let mut conn = Connection::Client(
                    ClientConnection::new(config.clone(), server_name)
                        .map_err(|err| PyRuntimeError::new_err(err.to_string()))?,
                );
                conn.set_buffer_limit(None);
                Ok(conn)
            }
            TLSConfigKind::Server(_) => Err(PyTypeError::new_err("a client TLS configuration is required")),
        }
    }

    pub(crate) fn make_connection(&self, server_hostname: Option<String>) -> PyResult<Connection> {
        let mut conn = match &self.kind {
            TLSConfigKind::Client { config, check_hostname } => {
                let server_name = match server_hostname {
                    Some(name) => ServerName::try_from(name).map_err(|err| PyValueError::new_err(err.to_string()))?,
                    None if !*check_hostname => {
                        ServerName::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED).into())
                    }
                    None => {
                        return Err(PyValueError::new_err("check_hostname requires server_hostname"));
                    }
                };
                Connection::Client(
                    ClientConnection::new(config.clone(), server_name)
                        .map_err(|err| PyRuntimeError::new_err(err.to_string()))?,
                )
            }
            TLSConfigKind::Server(config) => {
                if server_hostname.is_some() {
                    return Err(PyTypeError::new_err("server TLS does not use a server hostname"));
                }
                Connection::Server(
                    ServerConnection::new(config.clone()).map_err(|err| PyRuntimeError::new_err(err.to_string()))?,
                )
            }
        };
        conn.set_buffer_limit(None);
        Ok(conn)
    }
}

#[pymethods]
impl TLSConfig {
    fn alpn_protocols(&self, py: Python) -> Vec<Py<PyAny>> {
        let protocols = match &self.kind {
            TLSConfigKind::Client { config, .. } => &config.alpn_protocols,
            TLSConfigKind::Server(config) => &config.alpn_protocols,
        };
        protocols
            .iter()
            .map(|protocol| PyBytes::new(py, protocol).into_any().unbind())
            .collect()
    }
}

fn unsupported(reason: impl Into<String>) -> PyErr {
    PyNotImplementedError::new_err(reason.into())
}

fn make_roots(certificates: Vec<CertificateDer<'static>>) -> PyResult<Arc<RootCertStore>> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates {
        roots
            .add(certificate)
            .map_err(|err| unsupported(format!("invalid captured CA certificate: {err}")))?;
    }
    Ok(Arc::new(roots))
}

fn protocol_versions(tls12: bool, tls13: bool) -> PyResult<Vec<&'static SupportedProtocolVersion>> {
    let mut versions = Vec::with_capacity(2);
    if tls12 {
        versions.push(&rustls::version::TLS12);
    }
    if tls13 {
        versions.push(&rustls::version::TLS13);
    }
    if versions.is_empty() {
        return Err(unsupported("the SSLContext does not enable TLS 1.2 or TLS 1.3"));
    }
    Ok(versions)
}

fn build_client_config(
    state: &CaptureState,
    roots: Arc<RootCertStore>,
    provider: Arc<rustls::crypto::CryptoProvider>,
    versions: &[&'static SupportedProtocolVersion],
    verification: u8,
    check_hostname: bool,
) -> PyResult<ClientConfig> {
    if verification != VERIFY_REQUIRED && verification != VERIFY_OPTIONAL && verification != VERIFY_NONE {
        return Err(unsupported("unknown certificate verification mode"));
    }
    if verification == VERIFY_NONE && check_hostname {
        return Err(unsupported("CERT_NONE requires check_hostname=False"));
    }
    if verification != VERIFY_NONE && roots.is_empty() {
        return Err(unsupported("no CA roots were captured for client verification"));
    }

    let supported = provider.signature_verification_algorithms;
    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|err| unsupported(format!("cannot configure TLS versions: {err}")))?;
    let builder = match (verification, check_hostname) {
        (VERIFY_REQUIRED | VERIFY_OPTIONAL, true) => builder.with_root_certificates(roots),
        (VERIFY_REQUIRED | VERIFY_OPTIONAL, false) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ChainOnlyVerifier { roots, supported })),
        (VERIFY_NONE, false) => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifyVerifier { supported })),
        _ => return Err(unsupported("unknown certificate verification mode")),
    };
    let mut config = match (&state.cert_chain, &state.private_key) {
        (Some(chain), Some(key)) => builder
            .with_client_auth_cert(chain.clone(), key.clone_key())
            .map_err(|err| unsupported(format!("invalid client certificate or key: {err}")))?,
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(unsupported(
                "client certificate and private key must be captured together",
            ));
        }
    };
    config.alpn_protocols.clone_from(&state.alpn_protocols);
    Ok(config)
}

fn build_server_config(
    state: &CaptureState,
    roots: Arc<RootCertStore>,
    provider: Arc<rustls::crypto::CryptoProvider>,
    versions: &[&'static SupportedProtocolVersion],
    verification: u8,
) -> PyResult<ServerConfig> {
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .map_err(|err| unsupported(format!("cannot configure TLS versions: {err}")))?;
    let builder = match verification {
        VERIFY_NONE => builder.with_no_client_auth(),
        VERIFY_OPTIONAL | VERIFY_REQUIRED => {
            if roots.is_empty() {
                return Err(unsupported(
                    "client certificate verification requires captured CA roots",
                ));
            }
            let verifier_builder = WebPkiClientVerifier::builder_with_provider(roots, provider);
            let verifier = if verification == VERIFY_OPTIONAL {
                verifier_builder.allow_unauthenticated().build()
            } else {
                verifier_builder.build()
            }
            .map_err(|err| unsupported(format!("cannot configure client verification: {err}")))?;
            builder.with_client_cert_verifier(verifier)
        }
        _ => return Err(unsupported("unknown certificate verification mode")),
    };
    let (Some(chain), Some(key)) = (&state.cert_chain, &state.private_key) else {
        return Err(unsupported("a server certificate chain and private key are required"));
    };
    let mut config = builder
        .with_single_cert(chain.clone(), key.clone_key())
        .map_err(|err| unsupported(format!("invalid server certificate or key: {err}")))?;
    config.alpn_protocols.clone_from(&state.alpn_protocols);
    Ok(config)
}

#[pyfunction]
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn _make_tls_config(
    py: Python,
    capture: &Bound<SSLContextCapture>,
    server_side: bool,
    tls12: bool,
    tls13: bool,
    verification: u8,
    check_hostname: bool,
    cert_x509: usize,
    current_roots: Vec<Py<PyAny>>,
) -> PyResult<Py<TLSConfig>> {
    let state = {
        let capture = capture.borrow();
        capture.state.lock().unwrap().clone_state()
    };
    if let Some(reason) = state.unsupported {
        return Err(unsupported(reason));
    }
    if state.server_side != server_side {
        return Err(PyValueError::new_err(
            "SSLContext protocol does not match the TLS operation",
        ));
    }
    let current_roots = certificates_from_py(py, current_roots).map_err(unsupported)?;
    if roots_changed(&state.roots, &current_roots) {
        return Err(unsupported(
            "the SSLContext trust store changed outside rloop's capture instrumentation",
        ));
    }
    if cert_x509 > state.roots.len() {
        return Err(unsupported(
            "the SSLContext contains certificates that rloop cannot represent as trust anchors",
        ));
    }

    let versions = protocol_versions(tls12, tls13)?;
    let roots = if !server_side && verification == VERIFY_NONE {
        Arc::new(RootCertStore::empty())
    } else {
        make_roots(state.roots.clone())?
    };
    let provider = Arc::new(ring::default_provider());
    let kind = if server_side {
        TLSConfigKind::Server(Arc::new(build_server_config(
            &state,
            roots,
            provider,
            &versions,
            verification,
        )?))
    } else {
        TLSConfigKind::Client {
            config: Arc::new(build_client_config(
                &state,
                roots,
                provider,
                &versions,
                verification,
                check_hostname,
            )?),
            check_hostname,
        }
    };
    Py::new(py, TLSConfig { kind })
}

pub(crate) fn init_pymodule(module: &Bound<PyModule>) -> PyResult<()> {
    module.add_class::<SSLContextCapture>()?;
    module.add_class::<TLSConfig>()?;
    module.add_function(wrap_pyfunction!(_make_tls_config, module)?)?;
    Ok(())
}
