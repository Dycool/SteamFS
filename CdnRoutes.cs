namespace SteamFS;

// Learn only from actual chunk transfers on this depot. The manifest host
// already has a warm connection. Prefer it until another route proves faster.
internal sealed class CdnRoutes(int count)
{
    private sealed class Route
    {
        public int Busy, Samples;
        public double Cost;
        public long Last;
    }

    private readonly Route[] routes = Enumerable.Range(0, count).Select(_ => new Route()).ToArray();
    private long clock;

    internal int Acquire()
    {
        lock (routes)
        {
            clock++;
            int best = 0;
            double lowest = double.MaxValue;
            for (int i = 0; i < routes.Length; i++)
            {
                var route = routes[i];
                // Let an idle route compete again after a temporary slowdown.
                // Stagger reconsideration, with no synthetic probe traffic.
                double score = route.Busy == 0 && clock - route.Last > 128 ? 0 :
                    (route.Samples == 0 ? 40 : route.Cost) * (1 + route.Busy * .55);
                if (score < lowest) (best, lowest) = (i, score);
            }
            if (clock - routes[best].Last > 128 && routes[best].Busy == 0) routes[best].Samples = 0;
            routes[best].Last = clock;
            routes[best].Busy++;
            return best;
        }
    }

    internal void Release(int index, uint compressed, double elapsedMs, bool success)
    {
        lock (routes)
        {
            var route = routes[index];
            route.Busy--;
            // Approximate a typical transfer with a fixed latency component.
            // Limit the influence of handshakes and unusually long samples.
            double cost = Math.Clamp(elapsedMs / (.45 + .55 * compressed / 786432d), 2, 250);
            route.Cost = !success ? 250 : route.Samples == 0 ? Math.Min(cost, 65) :
                route.Cost + (cost - route.Cost) * (cost < route.Cost ? .25 : .08);
            route.Samples++;
        }
    }
}
