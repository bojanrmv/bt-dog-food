namespace Work;

/// Tests reach all of it and check little: most of its mutants survive.
public static class Quote
{
    public static int Of(int amount, int items)
    {
        var quote = amount * 3 / 100 + items * 2;
        if (amount > 1000)
        {
            quote -= amount / 200;
        }
        return quote + 4;
    }
}
