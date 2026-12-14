package example.tests;

import example.orders.Orders;
import org.junit.jupiter.api.Test;

class OrdersTest {
    private Orders orders;

    @Test
    void refreshesOrders() {
        orders.refresh();
    }
}
