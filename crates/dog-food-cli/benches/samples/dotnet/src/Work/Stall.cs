namespace Work;

/// One mutant waits forever; the others have several slow tests to pass.
public static class Stall
{
    public static void Pause(int first, int second) => Thread.Sleep(first + second);

    public static int Points(int amount, int items) => amount * 3 / 100 + items * 2 - amount / 200 + 4;
}
