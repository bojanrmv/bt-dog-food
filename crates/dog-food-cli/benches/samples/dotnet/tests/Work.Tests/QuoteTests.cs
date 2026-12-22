namespace Work.Tests;

public class QuoteTests
{
    [Fact]
    public void Costs_something() => Assert.NotEqual(0, Quote.Of(100, 1));
}
