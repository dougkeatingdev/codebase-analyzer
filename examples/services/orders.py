import boto3
import httpx
import psycopg
from kafka import KafkaProducer

API_ROOT = "https://billing.example.test/v1"
archive = boto3.client("s3")
producer = KafkaProducer()


class Billing:
    def __init__(self, client: httpx.AsyncClient):
        self.client = client

    async def capture(self, order_id):
        return await self.client.post(f"{API_ROOT}/capture/{order_id}")


def record(order):
    with psycopg.connect(order.database) as conn:
        conn.execute("INSERT INTO orders (id) VALUES (%s)", (order.id,))
    archive.put_object(Bucket="order-archive", Key=order.id, Body=order.data)
    producer.send("orders.created", order.data)


async def process(order, client: httpx.AsyncClient):
    billing = Billing(client)
    await billing.capture(order.id)
    record(order)
