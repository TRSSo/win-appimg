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

var attempts = File.ReadLines(args[2]).Select(x => JsonSerializer.Deserialize<Attempt>(x)!).ToArray();
var names = attempts.ToDictionary(x => x.name, StringComparer.OrdinalIgnoreCase);
var openIrps = new Dictionary<ulong, Open>();
var observations = new Dictionary<string, List<Open>>(StringComparer.OrdinalIgnoreCase);
var objects = new Dictionary<ulong, string>();
var cleanup = new Dictionary<ulong, List<Cleanup>>();
var cleanupIrps = new Dictionary<ulong, Cleanup>();
var closed = new Dictionary<ulong, List<long>>();
var writes = new Dictionary<string, List<(ulong Obj, int Pid, long At)>>(StringComparer.OrdinalIgnoreCase);
static long Time(TraceEvent e) => e.TimeStamp.ToUniversalTime().Ticks;
using var source = new ETWTraceEventSource(args[1]);
source.Kernel.FileIOCreate += e =>
{
    openIrps.Remove(e.IrpPtr);
    var leaf = Path.GetFileName(e.FileName ?? "");
    if (!names.ContainsKey(leaf)) return;
    openIrps[e.IrpPtr] = new(leaf, e.ProcessID, e.FileObject, Time(e), (int)e.CreateDisposition, (int)e.ShareAccess);
};
source.Kernel.FileIOOperationEnd += e =>
{
    if (cleanupIrps.Remove(e.IrpPtr, out var clean)) {
        clean.End = Time(e);
        clean.Status = e.NtStatus;
    }
    if (!openIrps.Remove(e.IrpPtr, out var x)) return;
    x.Status = e.NtStatus;
    x.End = Time(e);
    if (!observations.TryGetValue(x.Name, out var list)) observations[x.Name] = list = [];
    list.Add(x);
    if (x.Status == 0 && x.Obj != 0) objects[x.Obj] = x.Name;
};
source.Kernel.FileIOWrite += e =>
{
    var leaf = Path.GetFileName(e.FileName ?? "");
    if (!names.ContainsKey(leaf) && !objects.TryGetValue(e.FileObject, out leaf)) return;
    if (!writes.TryGetValue(leaf, out var list)) writes[leaf] = list = [];
    list.Add((e.FileObject, e.ProcessID, Time(e)));
};
source.Kernel.FileIOCleanup += e =>
{
    if (!objects.ContainsKey(e.FileObject)) return;
    if (!cleanup.TryGetValue(e.FileObject, out var list)) cleanup[e.FileObject] = list = [];
    var x = new Cleanup(Time(e));
    list.Add(x);
    if (e.IrpPtr != 0) cleanupIrps[e.IrpPtr] = x;
};
source.Kernel.FileIOClose += e =>
{
    if (!objects.ContainsKey(e.FileObject)) return;
    if (!closed.TryGetValue(e.FileObject, out var list)) closed[e.FileObject] = list = [];
    list.Add(Time(e));
};
source.Process();
Console.WriteLine("ETW_LOST " + source.EventsLost);
if (source.EventsLost != 0 || attempts.Length != 6400) throw new InvalidDataException("Incomplete capture.");
foreach (var group in attempts.GroupBy(x => x.mode))
    Console.WriteLine("SHARE_SUMMARY " + JsonSerializer.Serialize(new { mode = group.Key, n = group.Count(), errors32 = group.Count(x => x.code == 32) }));
foreach (var a in attempts.Where(x => x.code == 32))
{
    var opens = observations.GetValueOrDefault(a.name) ?? [];
    var error = opens.FirstOrDefault(x => x.Pid == a.pid && x.Status == unchecked((int)0xc0000043)
        && x.At >= a.read - TimeSpan.TicksPerMillisecond && x.At <= a.stop + TimeSpan.TicksPerMillisecond);
    int writer = a.mode == "overlay" ? a.overlay : a.pid;
    var matched = (writes.GetValueOrDefault(a.name) ?? []).Where(w => w.Pid == writer && w.At <= a.read + TimeSpan.TicksPerMillisecond)
        .OrderByDescending(w => w.At).FirstOrDefault();
    var cleaned = matched.Obj == 0 ? null :
        (cleanup.GetValueOrDefault(matched.Obj) ?? []).FirstOrDefault(t => t.Start >= matched.At);
    var endClose = matched.Obj == 0 ? 0 :
        (closed.GetValueOrDefault(matched.Obj) ?? []).Where(t => t >= matched.At).DefaultIfEmpty().Min();
    double? Relative(long ticks, long baseline) => ticks != 0 && baseline != 0 ? (ticks - baseline) / 10.0 : null;
    var writerOpen = opens.LastOrDefault(x => x.Obj == matched.Obj && x.Pid == writer && x.Status == 0 && x.At <= matched.At);
    Console.WriteLine("SHARE_ERROR " + JsonSerializer.Serialize(new {
        a.name, a.mode,
        errorEtw = error is not null, matchedWriter = writerOpen is not null, cleanupFound = cleaned is not null,
        failedOpenDurationUs = Relative(error?.End ?? 0, error?.At ?? 0),
        cleanupStartFromFailedOpenUs = Relative(cleaned?.Start ?? 0, error?.At ?? 0),
        cleanupEndFromFailedOpenUs = Relative(cleaned?.End ?? 0, error?.At ?? 0),
        cleanupEndFromFailedOpenEndUs = Relative(cleaned?.End ?? 0, error?.End ?? 0),
        closeFromFailedOpenUs = Relative(endClose, error?.At ?? 0),
        cleanupStatus = cleaned?.Status,
        writerShare = writerOpen?.Share, readerShare = error?.Share, writerDisposition = writerOpen?.Disposition,
        otherSuccessfulOpenPids = opens.Where(x => x.Status == 0 && x.At <= a.stop && x.Pid != writer && x.Pid != a.pid).Select(x => x.Pid).Distinct()
    }));
}
record Attempt(string name, string mode, int pid, int overlay, long start, long read, long stop, int code);
record Open(string Name, int Pid, ulong Obj, long At, int Disposition, int Share)
{
    public int Status { get; set; }
    public long End { get; set; }
}
record Cleanup(long Start)
{
    public long End { get; set; }
    public int Status { get; set; }
}
