pub async fn read_audit() -> reqwest::Result<reqwest::Response> {
    reqwest::get("https://audit.example.test/shipments").await
}
