namespace Shop.Tests;

public class SeenTests
{
    [Fact]
    public void Noted_once()
    {
        var seen = new Seen();
        seen.Note(3);
        Assert.Equal(1, seen.Count);
    }

    [Fact]
    public void A_low_first() => Assert.Equal(2, Seen.First([1]));

    [Fact]
    public void A_high_first() => Assert.Equal(1, Seen.First([9]));

    [Fact]
    public void No_first() => Assert.Throws<IndexOutOfRangeException>(() => Seen.First([]));

    [Fact]
    public void A_member_pays_nothing() => Assert.Equal(0, Seen.Fee(true, false));
}
