using example.orders;
using System.Threading.Tasks;
using Xunit;

namespace example.tests;

public class OrdersTests
{
    private readonly Orders orders;

    [Fact]
    public async Task RefreshesOrders()
    {
        await orders.Refresh();
    }
}
