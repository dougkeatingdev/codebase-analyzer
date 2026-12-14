import { SQSClient, SendMessageCommand } from "@aws-sdk/client-sqs";
import { Pool } from "pg";
import type { AxiosInstance } from "axios";

const config = { url: "https://notify.example.test/v1" } as const;
const queue = new SQSClient({});
const db = new Pool();

export class NotificationService {
    constructor(private readonly client: AxiosInstance) {}

    async notify(order: string) {
        await db.query("SELECT status FROM orders WHERE id = $1", [order]);
        await this.client.post(config.url + "/orders", { order });
        await queue.send(new SendMessageCommand({
            QueueUrl: "https://sqs.example.test/123456789012/notifications",
            MessageBody: order,
        }));
    }
}
