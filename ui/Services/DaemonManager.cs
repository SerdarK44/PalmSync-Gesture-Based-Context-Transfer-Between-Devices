using System.Diagnostics;
using System.IO;

namespace PalmSync.Tray.Services;

/// Runs palmsync-daemon.exe as a hidden child process inside the user's
/// session. Running here (not as a session-0 service) is what lets the daemon
/// read the user's VS Code window title and clipboard, and needs no admin.
public static class DaemonManager
{
    // Read without the lock by the Exited callback (see OnExited).
    private static volatile Process? _proc;
    private static volatile bool _stopping;
    private static readonly object Lock = new();

    public static bool IsRunning
    {
        get
        {
            lock (Lock)
            {
                return _proc is { HasExited: false };
            }
        }
    }

    public static string DaemonPath
    {
        get
        {
            // UI lives in {app}\ui; daemon is one level up in {app}
            var uiDir = AppContext.BaseDirectory;
            var candidate = Path.GetFullPath(Path.Combine(uiDir, "..", "palmsync-daemon.exe"));
            if (File.Exists(candidate)) return candidate;

            // Dev fallback: same directory
            var sameDir = Path.Combine(uiDir, "palmsync-daemon.exe");
            return File.Exists(sameDir) ? sameDir : candidate;
        }
    }

    /// (Re)start the daemon. Config (role, password, master addr) must already
    /// be written; the daemon reads it on launch.
    public static void Restart()
    {
        // The UI thread and the auto-restart can both get here; one at a time
        // so they never leave two daemons fighting over the ports.
        lock (RestartGate) RestartLocked();
    }

    private static readonly object RestartGate = new();

    private static void RestartLocked()
    {
        if (!File.Exists(DaemonPath))
            throw new FileNotFoundException(
                "palmsync-daemon.exe bulunamadı. PalmSync'i yeniden kur.", DaemonPath);

        Stop();

        // Kill any stray daemon from a previous UI instance / crash
        foreach (var p in Process.GetProcessesByName("palmsync-daemon"))
        {
            try { p.Kill(true); p.WaitForExit(2000); } catch { /* ignore */ }
            finally { p.Dispose(); }
        }

        var psi = new ProcessStartInfo
        {
            FileName = DaemonPath,
            WorkingDirectory = Path.GetDirectoryName(DaemonPath),
            UseShellExecute = false,
            CreateNoWindow = true,
        };

        lock (Lock)
        {
            _stopping = false;
            _proc = Process.Start(psi);
            if (_proc != null)
            {
                _proc.EnableRaisingEvents = true;
                var p = _proc;
                p.Exited += (_, _) => OnExited(p);
                AppLog.Debug($"Daemon başlatıldı (PID {_proc.Id})");
            }
        }
    }

    // Windows ends child processes with this code at sign-out / shutdown.
    private const int ExitTerminatedBySystem = 0x40010004;
    private const int MaxAutoRestarts = 5;
    private static readonly TimeSpan AutoRestartWindow = TimeSpan.FromMinutes(5);
    private static readonly Queue<DateTime> AutoRestarts = new();

    /// Without this a crashed or killed daemon left the session dead (no
    /// gestures, no transfers) until the user restarted PalmSync.
    private static void OnExited(Process p)
    {
        int code;
        try { code = p.ExitCode; } catch { code = -1; }

        // Never take Lock here: Stop() disposes the Process, and Dispose waits
        // for this callback to finish — holding Lock there froze the UI.
        // Stop() clears _proc before killing, so a deliberate stop returns here.
        if (_stopping || !ReferenceEquals(p, _proc) || code == ExitTerminatedBySystem) return;

        lock (AutoRestarts)
        {

            var now = DateTime.Now;
            while (AutoRestarts.Count > 0 && now - AutoRestarts.Peek() > AutoRestartWindow)
                AutoRestarts.Dequeue();
            if (AutoRestarts.Count >= MaxAutoRestarts)
            {
                AppLog.Error($"Arka plan servisi tekrar tekrar kapandı (çıkış kodu {code}); otomatik yeniden başlatma durduruldu. " +
                             "Ayrıntı için Daemon kayıtlarına bak.");
                return;
            }
            AutoRestarts.Enqueue(now);
        }

        AppLog.Warn($"Arka plan servisi beklenmedik şekilde kapandı (çıkış kodu {code}); yeniden başlatılıyor.");
        _ = Task.Run(async () =>
        {
            await Task.Delay(TimeSpan.FromSeconds(2));
            // A session change in the meantime already started (or stopped) one.
            if (_stopping || !ReferenceEquals(p, _proc)) return;
            try { Restart(); }
            catch (Exception ex) { AppLog.Error("Arka plan servisi yeniden başlatılamadı", ex); }
        });
    }

    public static void Stop()
    {
        Process? p;
        lock (Lock)
        {
            _stopping = true;
            p = _proc;
            _proc = null;
        }
        if (p == null) return;
        // Outside the lock: Dispose waits for a running Exited callback.
        try
        {
            if (!p.HasExited) { p.Kill(true); p.WaitForExit(2000); }
        }
        catch { /* ignore */ }
        p.Dispose();
    }
}
