package example.orders;

import example.messaging.Publisher;
import org.springframework.web.client.RestTemplate;

public class Orders {
    private final RestTemplate http;
    private final Publisher publisher;

    public Orders(RestTemplate http, Publisher publisher) {
        this.http = http;
        this.publisher = publisher;
    }

    public void refresh() {
        String result = http.getForObject("https://inventory.example.test/items", String.class);
        publisher.publish("orders.ready", result);
    }
}
