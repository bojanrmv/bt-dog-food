namespace Work;

/// Code a test runs hundreds of thousands of times. The loop is in the test:
/// one here would have mutants that never end.
public static class Hot
{
    public static int Mix(int sum, int step)
    {
        var next = (sum * 31 + step) % 65521;
        if (next % 2 == 0 && step > 3)
        {
            next += 3;
        }
        return next;
    }
}
