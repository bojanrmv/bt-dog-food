namespace Work;

/// Tested by classes whose fixture takes far longer to build than a test.
public sealed class Rates(int standard)
{
    public int Of(int amount, bool member)
    {
        var rate = member ? standard - 5 : standard;
        if (amount > 1000)
        {
            rate -= 2;
        }
        return amount * rate / 100;
    }

    public string Band(int amount)
    {
        if (amount < 100)
        {
            return "small";
        }
        return amount < 1000 ? "medium" : "large";
    }
}
