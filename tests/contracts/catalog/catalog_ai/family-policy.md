# AI family policy

## Rust replay debt

Rust seed loader must accept content_base64 file seeds (tests/contracts/recorder_v3_seeds.py, key content_base64)

Rust replay must honour provider_loopback match order "request" (sort by fake, method, path, query, body; tests/contracts/catalog/daemon_cases.py RequestOrderedCapture) and refuse any other order value

Rust replay must expand @loopback:<name>@ in request templates to the fake's base URL at send time
