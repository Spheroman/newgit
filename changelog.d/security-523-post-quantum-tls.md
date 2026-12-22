- HTTPS from the CLI and from `newgit serve` now uses hybrid post-quantum
  key exchange (X25519MLKEM768) wherever the server supports it
  ([#523](https://github.com/Spheroman/newgit/issues/523)).

  rustls now uses aws-lc-rs instead of ring, whose key exchange is
  classical only. Without this, a recording of today's traffic (tokens,
  tracker data, the GitHub SSH keys tracker encryption trusts) could be
  decrypted once a quantum computer can break ECDH. newgit.dev negotiates
  the hybrid group. GitHub does not offer it yet, so connections there
  fall back to X25519, as before. TLS 1.3 no longer offers AES-128-GCM:
  only AES-256-GCM and ChaCha20-Poly1305 remain. The release binary is
  about 1.4 MB larger, and startup time is unchanged.
