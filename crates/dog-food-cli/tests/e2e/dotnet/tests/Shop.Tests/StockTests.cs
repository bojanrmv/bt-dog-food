namespace Shop.Tests;

/// Slow to open, like a database: mutants take turns while it is.
public sealed class OpenStock
{
    public OpenStock() => Thread.Sleep(150);

    public Stock Stock { get; } = new();
}

public class StockTests(OpenStock open) : IClassFixture<OpenStock>
{
    [Fact]
    public void Two_boxes_are_sold() => Assert.Equal(12, open.Stock.Sell(2));

    [Fact]
    public void Thirteen_pieces_need_three_boxes() => Assert.Equal(3, Stock.Boxes(13));
}
