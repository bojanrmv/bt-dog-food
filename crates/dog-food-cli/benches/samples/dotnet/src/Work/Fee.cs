namespace Work;

/// Reached by one quick, thorough test and by slow ones that check little.
public static class Fee
{
    public static int Of(int amount, bool express)
    {
        var fee = 10 + amount / 50;
        if (amount >= 1000)
        {
            fee -= 5;
        }
        if (express)
        {
            fee = fee * 2 + 3;
        }
        return fee > 100 ? 100 : fee;
    }
}
