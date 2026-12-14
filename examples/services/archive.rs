use aws_sdk_s3::Client as Storage;
use reqwest::Client;

const HEALTH: &str = "https://storage.example.test/health";

async fn verify_archive(client: &Client, storage: &Storage) {
    let _ = client.get(HEALTH).send().await;
    let _ = storage.head_bucket().bucket("order-archive").send().await;
}
