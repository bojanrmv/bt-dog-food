namespace Work;

/// Built once per process, when a test first reads it.
public static class Table
{
    private static readonly string[] Names = { "red", "green", "blue", "cyan" };

    private static readonly int[] Weights = { 2 + 1, 5 - 1, 3 * 2, 9 };

    public static string Name(int index) => Names[index];

    public static int Weight(int index) => Weights[index];
}
