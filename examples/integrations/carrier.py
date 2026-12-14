import httpx


async def reserve(order_id: str):
    async with httpx.AsyncClient(base_url="https://carrier.example.test/api") as client:
        response = await client.post(f"/pickups/{order_id}")
        return response.json()
