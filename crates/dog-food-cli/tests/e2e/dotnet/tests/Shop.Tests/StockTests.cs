namespace Shop.Tests;

public class StockTests(Stock stock) : IClassFixture<Stock>
{
    [Fact]
    public void Two_are_sold() => Assert.Equal(2, stock.Sell(2));
}
