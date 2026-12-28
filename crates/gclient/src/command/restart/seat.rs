pub(super) async fn send_restart(
    _address: std::net::SocketAddr,
    _token: &str,
    _force: bool,
    _terminals: bool,
) -> Result<reqwest::Response, &'static str> {
    Err("signed seat restart is not implemented")
}
