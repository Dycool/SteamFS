namespace SteamFS;

internal enum ReadMode { Demand, Fixed, Sequential, Adaptive, Correlated, Legacy }

internal sealed record ReadPolicy(ReadMode Mode = ReadMode.Adaptive, int RamMiB = 8192, int? Transfers = null)
{
    internal static ReadPolicy EnvironmentSettings()
    {
        static int? Number(string name, int min, int max)
        {
            string? value = Environment.GetEnvironmentVariable(name);
            if (value == null) return null;
            if (int.TryParse(value, out int n) && n >= min && n <= max) return n;
            throw new ArgumentException($"{name} must be between {min} and {max}.");
        }
        var mode = Environment.GetEnvironmentVariable("STEAMFS_READ_MODE") ?? "Adaptive";
        if (!Enum.TryParse<ReadMode>(mode, true, out var selected) || !Enum.IsDefined(selected))
            throw new ArgumentException("Expected Demand, Fixed, Sequential, Adaptive, Correlated or Legacy.");
        return new(selected, Number("STEAMFS_RAM_MIB", 32, 8192) ?? 8192,
            Number("STEAMFS_TRANSFERS", 2, 16));
    }
}

// One bounded state per recently accessed file. Train only on actual reads.
// Work in byte offsets for strides and manifest indices for contiguous scans.
internal sealed class AccessPattern
{
    private ulong lastOffset, lastEnd;
    private long delta;
    private int repeats, lastChunk = -1, streak;
    private long contiguous;
    private int depth = 1;
    private int ceiling = 10;
    internal int Generation { get; private set; }

    internal readonly record struct Prediction(int Count, long Stride = 0);
    internal Prediction Observe(ReadMode mode, ulong offset, int length, int first, int last, bool useful)
    {
        bool contiguousRead = lastChunk >= 0 && lastEnd == offset;
        contiguous = contiguousRead ? contiguous + length : length;
        long step = (long)offset - (long)lastOffset;
        bool adjacent = lastChunk >= 0 && first == lastChunk + 1;
        bool same = first == lastChunk;
        bool repeated = lastChunk >= 0 && step != 0 && step == delta;
        repeats = repeated ? Math.Min(16, repeats + 1) : 0;
        delta = step;
        lastOffset = offset;
        lastEnd = offset + (uint)length;
        if (contiguousRead || adjacent)
        {
            if (!same || first != last) streak = Math.Min(16, streak + 1);
        }
        else if (!same)
        {
            streak = 0;
            if (!repeated)
            {
                // A short scan followed by a jump should not keep paying for
                // the maximum window. Recover gradually on successful reads.
                if (depth > 1) ceiling = Math.Max(2, ceiling / 2);
                Generation++;
                depth = 1;
            }
        }
        lastChunk = last;

        if (mode == ReadMode.Fixed) return new(contiguousRead || adjacent ? 4 : 0);
        if (useful)
        {
            if (streak >= 8 || repeats >= 8) ceiling = Math.Min(10, ceiling + 1);
            depth = Math.Min(ceiling, depth + 2);
        }
        if ((mode is ReadMode.Adaptive or ReadMode.Correlated) && repeats >= 2 && !contiguousRead && !adjacent && !same)
            return new(Math.Min(8, Math.Min(depth + 1, repeats)), step);
        if ((contiguous >= 512 * 1024 && contiguousRead) || (streak > 0 && (adjacent || contiguousRead)))
            return new(Math.Min(ceiling, Math.Max(depth, Math.Min(4, streak))));
        return default;
    }
}

// Optional experiment for recurring non-spatial sequences. A different
// successor immediately revokes confidence. State never leaves this reader.
internal sealed class Transitions
{
    internal readonly record struct Key(DepotFile File, int Index);
    private readonly Dictionary<Key, (Key Next, bool Confirmed, long Age)> edges = [];
    private Key? previous;
    private long clock;

    internal void Observe(Key current)
    {
        if (previous == current) return;
        if (previous is { } from)
        {
            if (edges.Count >= 4096 && !edges.ContainsKey(from))
                edges.Remove(edges.Keys.First());
            edges[from] = (current, TryNext(from, out var next, false) && next == current, ++clock);
        }
        previous = current;
    }

    internal bool TryNext(Key from, out Key next, bool confirmed = true)
    {
        bool found = edges.TryGetValue(from, out var edge);
        next = edge.Next;
        return found && (!confirmed || edge.Confirmed) && clock - edge.Age <= 4096;
    }
}
