namespace Work;

/// Loops that never end when their step changes.
public static class Endless
{
    public static int Halvings(int value)
    {
        var count = 0;
        while (value > 0)
        {
            value -= 4;
            count++;
        }
        return count;
    }
}
