using System.Net.Http;
using System.Threading.Tasks;
using example.messaging;

namespace example.orders;

public sealed class Orders
{
    private readonly HttpClient http;
    private readonly Publisher publisher;

    public Orders(HttpClient http, Publisher publisher)
    {
        this.http = http;
        this.publisher = publisher;
    }

    public async Task Refresh()
    {
        var result = await http.GetStringAsync("https://billing.example.test/orders");
        publisher.publish("orders.billed", result);
    }
}
