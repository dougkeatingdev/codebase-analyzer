import axios from "axios";

const telemetry = axios.create({ baseURL: "https://events.example.test/v1" });

export async function submitShipment(orderId: string) {
    const response = await fetch("/shipments", {
        method: "POST",
        body: JSON.stringify({ order_id: orderId }),
    });
    await telemetry.post("/submitted", { status: response.status });
    return response.json();
}

export function readCallback(url: string) {
    return fetch(url);
}
