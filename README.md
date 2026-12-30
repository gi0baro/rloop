# RLoop

RLoop is an [AsyncIO](https://docs.python.org/3/library/asyncio.html) selector event loop implemented in Rust on top of the [mio crate](https://github.com/tokio-rs/mio).

> **Warning**: RLoop is currently a work in progress and definitely not suited for *production usage*.

> **Note:** RLoop is available on Unix systems only.

## Installation

```bash
pip install rloop
```

## Usage

```python
import asyncio
import rloop

asyncio.set_event_loop_policy(rloop.EventLoopPolicy())
loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
```

## TLS

RLoop supports native TLS over its existing TCP APIs using rustls with the ring provider. Create and configure contexts with `rloop.create_ssl_context(protocol)` and pass the resulting stdlib `ssl.SSLContext` to the TLS arguments.

Uncaptured contexts and configurations that rloop cannot represent fail explicitly before socket ownership is transferred. Certificate verification follows the context's `verify_mode` and `check_hostname` settings; disabling hostname checking still verifies the certificate chain, while `CERT_NONE` also disables chain and identity verification but retains handshake-signature verification. Rustls/webpki trust-anchor expiry and policy decisions can differ from OpenSSL, and certificates webpki cannot parse or scoped IPv6 names are rejected.

Default trust uses eagerly captured CA files. Hashed CA directories and explicit `capath` are not supported; if no default CA file is available, set `SSL_CERT_FILE` or call `load_verify_locations(cafile=...)` or `load_verify_locations(cadata=...)`. `peercert` and `cipher` currently return the supplied default.

`ssl_object` is unsupported: `transport.get_extra_info('ssl_object')` returns `None`.

## Differences from stdlib

At current time, when compared with the stdlib's event loop, RLoop doesn't support the following features:

- Unix Domain Sockets
- debugging

RLoop also doesn't implement the following methods:

- `loop.sendfile`
- `loop.connect_accepted_socket`
- `loop.sock_recvfrom`
- `loop.sock_recvfrom_into`
- `loop.sock_sendto`
- `loop.sock_sendfile`

### `call_later` with negative delays

While the stdlib's event loop will use the actual delay of callbacks when `call_later` is used with negative numbers, RLoop will treat those as `call_soon`, and thus the effective order will follow the invocation order, not the delay.

## License

RLoop is released under the BSD License.
