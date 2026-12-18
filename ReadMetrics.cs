using System.Diagnostics;

namespace SteamFS;

// Fixed memory, eight buckets per power of two, times in microseconds.
// Report upper bucket edges. No offsets, paths or per-read history.
internal sealed class Latency
{
    private readonly long[] bins = new long[257];
    internal void Record(long since)
    {
        double us = Stopwatch.GetElapsedTime(since).TotalMicroseconds;
        int i = us <= 1 ? 0 : Math.Min(256, (int)Math.Ceiling(8 * Math.Log2(us)));
        Interlocked.Increment(ref bins[i]);
    }

    internal double Percentile(int p)
    {
        long target = (bins.Sum() * p + 99) / 100;
        if (target == 0) return 0;
        for (int i = 0; i < bins.Length; i++)
            if ((target -= bins[i]) <= 0) return Math.Pow(2, i / 8d) / 1000;
        return 0;
    }
    public override string ToString() => $"{Percentile(50):F3}/{Percentile(95):F3}/{Percentile(99):F3}";
}

internal sealed class ReadMetrics
{
    internal readonly Latency Reads = new(), Queue = new(), Fetch = new();
    // Integrate wall time with outstanding demand transfers, including
    // promotions. Overlapping waits are counted once regardless of fanout.
    private readonly long[] occupied = new long[3];
    private long changed;
    internal int Waiting { get; private set; }
    internal void ChangeDemand(int delta)
    {
        long now = Stopwatch.GetTimestamp();
        if (Waiting > 0) occupied[Waiting == 1 ? 0 : Waiting <= 3 ? 1 : 2] += now - changed;
        changed = now;
        Waiting += delta;
    }
    private double Seconds(int i) => occupied[i] / (double)Stopwatch.Frequency;
    internal long SpecBytes, UsedBytes, SpecCount, Useful, Promotions, Canceled, Joins, Requests, Ready;
    internal long Unused => SpecBytes - UsedBytes;
    public override string ToString() =>
        $"RAM {Ready}/{Requests} chunks, joined {Joins}, prefetch used {Useful}/{SpecCount}, " +
        $"spec {SpecBytes} B, unused {Unused} B, promoted {Promotions}, canceled {Canceled}, " +
        $"p50/p95/p99 ms read {Reads}, demand queue {Queue}, transfer {Fetch}, " +
        $"pending demand seconds (1/2-3/4+) {Seconds(0):F1}/{Seconds(1):F1}/{Seconds(2):F1}";
}

// Tune only when enough work was offered to saturate the current limit.
// Service time includes verification and decoding. Avoid increasing the
// window if a previous increase only raised latency without increasing rate.
internal sealed class TransferLimit(int maximum, bool adaptive)
{
    internal int Current { get; private set; } = adaptive ? Math.Min(12, maximum) : maximum;
    private long started, bytes;
    private double totalMs, priorRate, priorLatency;
    private int samples;
    internal void Complete(long start, int payload, bool full, bool pressure, bool success)
    {
        if (!adaptive) return;
        if (pressure || !success)
        {
            Current = Math.Max(Math.Min(3, maximum), Current / 2);
            samples = 0;
            bytes = 0;
            totalMs = 0;
            priorRate = 0;
            return;
        }
        if (!full) return;
        if (samples == 0) started = start;
        started = Math.Min(started, start);
        bytes += payload;
        totalMs += Stopwatch.GetElapsedTime(start).TotalMilliseconds;
        if (++samples < 24) return;
        double rate = bytes / Math.Max(1, Stopwatch.GetElapsedTime(started).TotalMilliseconds);
        double latency = totalMs / samples;
        if (priorRate > 0 && latency > priorLatency * 1.25 && rate < priorRate * 1.05)
            Current = Math.Max(Math.Min(3, maximum), Current - 2);
        else if (rate >= priorRate * .95)
            Current = Math.Min(maximum, Current + 1);
        priorLatency = latency;
        priorRate = rate;
        samples = 0;
        bytes = 0;
        totalMs = 0;
    }
}
