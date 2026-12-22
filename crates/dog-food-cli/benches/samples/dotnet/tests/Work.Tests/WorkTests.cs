namespace Work.Tests;

public class HotTests
{
    [Fact]
    public void Mixes_many_steps()
    {
        var sum = 7;
        for (var step = 0; step < 300_000; step++)
        {
            sum = Hot.Mix(sum, step);
        }
        Assert.Equal(10235, sum);
    }

    /// Checks nothing: mutants that get this test first need the other one too.
    [Fact]
    public void Mixes_without_failing()
    {
        for (var step = 0; step < 300_000; step++)
        {
            Hot.Mix(step, step);
        }
    }
}

/// Stands for a host or a database: slow to start, quick to use.
public sealed class SlowRates
{
    public Rates Rates { get; }

    public SlowRates()
    {
        Thread.Sleep(400);
        Rates = new Rates(20);
    }
}

public class RatesTests(SlowRates slow) : IClassFixture<SlowRates>
{
    [Fact]
    public void Members_pay_less() => Assert.Equal(75, slow.Rates.Of(500, true));

    [Fact]
    public void Others_pay_the_standard_rate() => Assert.Equal(100, slow.Rates.Of(500, false));

    [Fact]
    public void Large_amounts_pay_less() => Assert.Equal(360, slow.Rates.Of(2000, false));

    [Fact]
    public void Bands_by_amount() =>
        Assert.Equal(["small", "medium", "large"], [slow.Rates.Band(50), slow.Rates.Band(500), slow.Rates.Band(5000)]);
}

public class TableTests
{
    [Fact]
    public void Green_is_second() => Assert.Equal("green", Table.Name(1));

    [Fact]
    public void Weights_by_index() => Assert.Equal([3, 4, 6], [Table.Weight(0), Table.Weight(1), Table.Weight(2)]);
}

public class EndlessTests
{
    [Fact]
    public void Sixteen_takes_four() => Assert.Equal(4, Endless.Halvings(16));
}

public class FeeTests
{
    [Fact]
    public void Of_every_kind() =>
        Assert.Equal([12, 27, 25, 53, 100, 100], [
            Fee.Of(100, false), Fee.Of(100, true), Fee.Of(1000, false),
            Fee.Of(1000, true), Fee.Of(9000, false), Fee.Of(2200, true)]);
}

/// Stand for tests that go through a whole application.
public class CheckoutTests
{
    [Fact]
    public void Pays_for_a_parcel() => Slowly(100);

    [Fact]
    public void Pays_for_a_letter() => Slowly(20);

    [Fact]
    public void Pays_for_a_pallet() => Slowly(5000);

    private static void Slowly(int amount)
    {
        Thread.Sleep(200);
        Assert.InRange(Fee.Of(amount, false), 0, 100);
        Assert.InRange(Quote.Of(amount, 2), -1_000_000, 1_000_000);
    }
}
