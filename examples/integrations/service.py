from fastapi import FastAPI

from carrier import reserve as book

app = FastAPI()


@app.post("/shipments")
async def create_shipment(order: dict):
    """Book a pickup with the carrier."""
    return await book(order["order_id"])
