using Microsoft.Data.Sqlite;

namespace SteamFS;

// Only user writes are stored here. A missing range reads through to the
// manifest up to BaseLength, and as zeros past a truncate/extension.
internal sealed class Overlay : IDisposable
{
    internal record Row(string Path, int Kind, string Source, string Hash, long BaseLength, long Size, long Time);
    private readonly SqliteConnection db;
    private readonly FileStream lease;
    private SqliteTransaction? tx;
    internal string Location { get; }

    internal Overlay(string directory)
    {
        Directory.CreateDirectory(directory);
        Location = Path.Combine(directory, "changes.db");
        lease = new FileStream(Location + ".lock", FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        db = new SqliteConnection(new SqliteConnectionStringBuilder { DataSource = Location, Pooling = false }.ToString());
        try
        {
            db.Open();
            db.CreateCollation("WINPATH", StringComparer.OrdinalIgnoreCase.Compare);
            Run("""
                PRAGMA journal_mode=WAL;
                PRAGMA synchronous=FULL;
                CREATE TABLE IF NOT EXISTS files (
                    app INTEGER, path TEXT, kind INTEGER, source TEXT, hash TEXT,
                    base INTEGER, size INTEGER, time INTEGER, PRIMARY KEY(app,path));
                CREATE TABLE IF NOT EXISTS writes (
                    app INTEGER, path TEXT, start INTEGER, bytes BLOB, PRIMARY KEY(app,path,start));
                CREATE UNIQUE INDEX IF NOT EXISTS file_names ON files(app,path COLLATE WINPATH);
                """);
        }
        catch { Dispose(); throw; }
    }

    private SqliteCommand Command(string sql, params object[] args)
    {
        var cmd = db.CreateCommand();
        cmd.Transaction = tx;
        cmd.CommandText = sql;
        for (int i = 0; i < args.Length; i++) cmd.Parameters.AddWithValue("$" + i, args[i]);
        return cmd;
    }

    private void Run(string sql, params object[] args)
    {
        using var cmd = Command(sql, args);
        cmd.ExecuteNonQuery();
    }

    private void Commit(Action operation)
    {
        lock (db)
        {
            using var transaction = db.BeginTransaction();
            tx = transaction;
            try { operation(); transaction.Commit(); }
            finally { tx = null; }
        }
    }

    public List<Row> Rows(uint app)
    {
        lock (db)
        {
            using var cmd = Command("SELECT path,kind,source,hash,base,size,time FROM files WHERE app=$0 ORDER BY length(path)", (long)app);
            using var r = cmd.ExecuteReader();
            List<Row> rows = [];
            while (r.Read()) rows.Add(new(r.GetString(0), r.GetInt32(1), r.GetString(2), r.GetString(3),
                r.GetInt64(4), r.GetInt64(5), r.GetInt64(6)));
            return rows;
        }
    }

    private void Save(long app, Row row) =>
        Run("INSERT OR REPLACE INTO files VALUES($0,$1,$2,$3,$4,$5,$6,$7)",
            app, row.Path, row.Kind, row.Source, row.Hash, row.BaseLength, row.Size, row.Time);

    public List<(long Start, byte[] Data)> Ranges(long app, string path, long start, long end)
    {
        lock (db)
        {
            using var cmd = Command("""
                SELECT start,bytes FROM writes WHERE app=$0 AND path=$1
                AND start >= COALESCE((SELECT max(start) FROM writes
                    WHERE app=$0 AND path=$1 AND start<=$2),$2)
                AND start<$3 AND start+length(bytes)>$2 ORDER BY start
                """, app, path, start, end);
            using var reader = cmd.ExecuteReader();
            List<(long, byte[])> ranges = [];
            while (reader.Read()) ranges.Add((reader.GetInt64(0), (byte[])reader[1]));
            return ranges;
        }
    }

    public void Update(long app, Row row, long start, byte[]? data) => Commit(() =>
    {
        long end = data == null ? long.MaxValue : checked(start + data.Length);
        void Insert(long offset, byte[] slice) =>
            Run("INSERT INTO writes VALUES($0,$1,$2,$3)", app, row.Path, offset, slice);

        if (data == null)
            Run("DELETE FROM writes WHERE app=$0 AND path=$1 AND start>=$2", app, row.Path, start);
        foreach (var (pos, old) in Ranges(app, row.Path, start, end))
        {
            Run("DELETE FROM writes WHERE app=$0 AND path=$1 AND start=$2", app, row.Path, pos);
            if (pos < start) Insert(pos, old[..checked((int)(start - pos))]);
            if (pos + old.Length > end) Insert(end, old[checked((int)(end - pos))..]);
        }
        if (data != null && data.Length != 0) Insert(start, data);
        Save(app, row);
    });

    public void Remove(long app, string path, Row? replacement = null) => Commit(() =>
    {
        if (replacement != null)
        {
            bool same = string.Equals(path, replacement.Path, StringComparison.OrdinalIgnoreCase);
            if (!same)
                Run("DELETE FROM writes WHERE app=$0 AND path=$1 COLLATE WINPATH", app, replacement.Path);
            Run("UPDATE writes SET path=$2 WHERE app=$0 AND path=$1", app, path, replacement.Path);
            Save(app, replacement);
            if (same) return;
        }
        Run("DELETE FROM writes WHERE app=$0 AND path=$1", app, path);
        Save(app, new Row(path, -1, "", "", 0, 0, 0));
    });

    public void Dispose()
    {
        db.Dispose();
        lease.Dispose();
    }
}
