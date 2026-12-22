namespace Shop;

/// Conditions whose mutants skip more than a value.
public class Seen
{
    private readonly HashSet<int> seen = new();

    public int Count => seen.Count;

    public int Note(int x)
    {
        if (!seen.Add(x))
        {
            return 1;
        }
        return 0;
    }

    public static int First(int[] xs) => xs[0] > 3 ? 1 : 2;

    public static int Fee(bool member, bool abroad) => member && !abroad ? 0 : 5;
}
