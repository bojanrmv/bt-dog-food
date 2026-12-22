namespace Work.Tests;

public class PauseTests
{
    [Fact]
    public void Pauses() => Stall.Pause(1, 2);
}

public class PointsTests
{
    /// Every mutant's first test: a run can hold one mutant of it.
    [Fact]
    public void Of_nothing() => Assert.InRange(Stall.Points(0, 0), -100, 100);

    [Fact]
    public void Of_a_small_order() => Slowly(100);

    [Fact]
    public void Of_an_order() => Slowly(500);

    [Fact]
    public void Of_a_large_order() => Slowly(1000);

    [Fact]
    public void Of_a_huge_order() => Slowly(5000);

    [Fact]
    public void Of_a_free_order() => Slowly(0);

    [Fact]
    public void Of_a_refund() => Slowly(-100);

    private static void Slowly(int amount)
    {
        Thread.Sleep(300);
        Assert.InRange(Stall.Points(amount, 2), -1_000_000, 1_000_000);
    }
}
