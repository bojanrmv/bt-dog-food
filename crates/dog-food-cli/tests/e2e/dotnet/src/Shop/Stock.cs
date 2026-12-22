namespace Shop;

/// Remembers what was sold: a test that shares it passes only once.
public sealed class Stock
{
    private int sold;

    public int Sell(int boxes) => sold += boxes * 6;

    public static int Boxes(int pieces) => (pieces + 5) / 6;
}
