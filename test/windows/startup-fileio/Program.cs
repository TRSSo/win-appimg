using Microsoft.Diagnostics.Tracing;
using Microsoft.Diagnostics.Tracing.Parsers;
using Microsoft.Diagnostics.Tracing.Session;
using System.Text.Json;

if (args.Length == 4 && args[0] == "capture")
{
    using var session = new TraceEventSession("WinAppImg-Startup-FileIo", args[1])
    {
        StopOnDispose = true,
        BufferSizeMB = 128,
    };
    session.EnableKernelProvider(KernelTraceEventParser.Keywords.Process |
        KernelTraceEventParser.Keywords.Thread | KernelTraceEventParser.Keywords.ImageLoad |
        KernelTraceEventParser.Keywords.DiskIO | KernelTraceEventParser.Keywords.DiskFileIO |
        KernelTraceEventParser.Keywords.FileIO | KernelTraceEventParser.Keywords.FileIOInit);
    File.WriteAllText(args[2], "");
    var limit = DateTime.UtcNow.AddMinutes(15);
    while (!File.Exists(args[3]) && DateTime.UtcNow < limit) Thread.Sleep(100);
    if (!File.Exists(args[3])) throw new TimeoutException("File I/O capture timed out.");
    return;
}
if (args.Length != 3 || args[0] != "analyze") throw new ArgumentException("Expected capture or analyze.");

var windows = File.ReadLines(args[2]).Select(line => JsonSerializer.Deserialize<Window>(line)!).ToArray();
if (windows.Length == 0) throw new InvalidDataException("No successful measured launches.");
var byPid = new Dictionary<int, List<Bucket>>();
var buckets = new List<Bucket>();
foreach (var sample in windows)
{
    foreach (var (role, pid) in new[] { ("app", sample.app), ("overlay", sample.overlay), ("dwarfs", sample.dwarfs), ("memfs", sample.memfs) })
    {
        if (pid <= 0) continue;
        var bucket = new Bucket(sample, role);
        if (!byPid.TryGetValue(pid, out var entries)) byPid[pid] = entries = [];
        entries.Add(bucket);
        buckets.Add(bucket);
    }
}
Bucket? Find(TraceEvent e)
{
    long ticks = e.TimeStamp.ToUniversalTime().Ticks;
    return byPid.TryGetValue(e.ProcessID, out var items)
        ? items.FirstOrDefault(b => ticks >= b.Window.fromTicks && ticks <= b.Window.untilTicks)
        : null;
}
var pending = new Dictionary<ulong, Pending>();
void Start(TraceEvent e, ulong irp, string operation, int bytes, string? path)
{
    // Unrelated initiations invalidate a stale entry if Windows reuses an IRP address.
    pending.Remove(irp);
    var bucket = Find(e);
    if (bucket is null) return;
    var entry = bucket.Ops[operation];
    entry.Count++;
    entry.RequestedBytes += Math.Max(0, bytes);
    var group = operation == "open" ? ClassifyPath(bucket.Window, path) : "";
    if (operation == "open")
    {
        if (!bucket.OpenPath.TryGetValue(group, out var category))
            bucket.OpenPath[group] = category = new Operation();
        category.Count++;
    }
    if (irp != 0) pending[irp] = new(bucket, operation, e.TimeStampRelativeMSec,
        Path.GetFileName(path ?? "").ToLowerInvariant(), group);
}
string ClassifyPath(Window w, string? raw)
{
    if (string.IsNullOrEmpty(raw)) return "unnamed";
    var name = raw.Replace('/', '\\');
    if (name.StartsWith(@"\\?\") || name.StartsWith(@"\??\")) name = name[4..];
    foreach (var (role, root) in new[] { ("upper", w.upperNt), ("upper", w.upper), ("lower", w.lowerNt), ("lower", w.lower) })
    {
        var prefix = root?.TrimEnd('\\');
        if (string.IsNullOrEmpty(prefix)) continue;
        if (name.Equals(prefix, StringComparison.OrdinalIgnoreCase)) return role + ":<root>";
        if (name.StartsWith(prefix + "\\", StringComparison.OrdinalIgnoreCase))
        {
            var relative = name[(prefix.Length + 1)..].TrimEnd('\\').ToLowerInvariant();
            if (relative == "plugins" || (relative.StartsWith("plugins\\") && relative.Count(x => x == '\\') == 1 && !Path.HasExtension(relative)))
                return role + ":plugins-dir";
            return role + ":" + (relative.EndsWith(".dll") ? "dll" : relative == "probe.txt" ? "probe" : "other");
        }
    }
    var leaf = Path.GetFileName(name).ToLowerInvariant();
    return leaf is "plugins" or "mimetools" or "nppconverter" or "nppexport" ? "unmapped:plugins-dir-name" : "unmapped:other";
}
using var source = new ETWTraceEventSource(args[1]);
source.Kernel.FileIOCreate += e => Start(e, e.IrpPtr, "open", 0, e.FileName);
source.Kernel.FileIORead += e => Start(e, e.IrpPtr, "read", e.IoSize, e.FileName);
source.Kernel.FileIOWrite += e => Start(e, e.IrpPtr, "write", e.IoSize, e.FileName);
source.Kernel.FileIOQueryInfo += e => Start(e, e.IrpPtr, "query", 0, e.FileName);
source.Kernel.FileIODirEnum += e => Start(e, e.IrpPtr, "enum", 0, e.DirectoryName);
source.Kernel.ImageLoad += e => { if (Find(e) is { } b) b.Images++; };
source.Kernel.FileIOOperationEnd += e =>
{
    if (!pending.Remove(e.IrpPtr, out var p) || e.TimeStamp.ToUniversalTime().Ticks > p.Bucket.Window.untilTicks) return;
    var elapsed = e.TimeStampRelativeMSec - p.Start;
    if (elapsed < 0) return;
    var t = p.Bucket.Ops[p.Operation];
    t.Completed++;
    t.Ms += elapsed;
    if (e.NtStatus < 0) t.Errors++;
    if (p.Operation == "open" && p.Bucket.OpenPath.TryGetValue(p.Group, out var group))
    {
        group.Completed++;
        group.Ms += elapsed;
        if (e.NtStatus < 0) group.Errors++;
    }
    if (p.Path.Length > 0)
    {
        var key = (p.Operation, p.Path);
        p.Bucket.Paths[key] = p.Bucket.Paths.GetValueOrDefault(key) + elapsed;
    }
};
source.Process();
Console.WriteLine("ETW_LOST " + source.EventsLost);
if (source.EventsLost != 0) throw new InvalidDataException("ETW dropped events; do not compare this trace.");
foreach (var b in buckets)
{
    Console.WriteLine("FILEIO " + JsonSerializer.Serialize(new {
        b.Window.mode, b.Window.round, b.Role, b.Images, b.Ops, b.OpenPath,
        Top = b.Paths.OrderByDescending(p => p.Value).Take(6)
            .Select(p => new { Op = p.Key.Item1, Path = p.Key.Item2, Ms = p.Value })
    }));
}
if (buckets.Where(b => b.Role == "app").Any(b => b.Ops["open"].Completed == 0 || b.Ops["read"].Completed == 0))
    throw new InvalidDataException("An app time window had no matched file-open/read events.");

record Window(string mode, int round, long fromTicks, long untilTicks, int app, int overlay, int dwarfs, int memfs, string upper, string lower, string upperNt, string lowerNt);
record Pending(Bucket Bucket, string Operation, double Start, string Path, string Group);
class Bucket(Window window, string role)
{
    public Window Window { get; } = window;
    public string Role { get; } = role;
    public int Images;
    public Dictionary<string, Operation> Ops { get; } = new[] {"open", "read", "query", "enum", "write"}.ToDictionary(x => x, _ => new Operation());
    public Dictionary<string, Operation> OpenPath { get; } = [];
    public Dictionary<(string, string), double> Paths { get; } = [];
}
class Operation
{
    public int Count { get; set; }
    public int Completed { get; set; }
    public int Errors { get; set; }
    public long RequestedBytes { get; set; }
    public double Ms { get; set; }
}
