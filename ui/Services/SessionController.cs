using System.IO;
using System.Net;

namespace PalmSync.Tray.Services;

/// High-level session operations shared by the Home UI: start hosting,
/// join a session, and stop. Writes config then (re)launches the daemon.
public static class SessionController
{
    private const ushort DefaultPort = 9001;

    public record HostInfo(string Code, string Password, string Ip);

    /// Begin hosting. Detects the LAN IP, generates a password, writes config
    /// as master, and launches the daemon. Returns the shareable code+password.
    public static HostInfo StartHosting()
    {
        var ip = NetworkInfo.GetLanIp()
            ?? throw new InvalidOperationException(
                "Yerel ağ bağlantısı bulunamadı. Wi-Fi'ya ya da kabloya bağlanıp tekrar dene.");

        // Kept between sessions: computers that joined before reconnect by themselves.
        var password = Pairing.HostPassword();
        var code = SessionCode.Encode(ip, DefaultPort);

        var cfg = ConfigManager.Load();
        cfg.Role = "master";
        cfg.MasterAddr = ip.ToString();
        cfg.MasterPort = DefaultPort;
        cfg.Password = password;
        ConfigManager.Save(cfg);

        DaemonManager.Restart();

        // Make sure inbound connections can reach us (self-heals a missing
        // installer rule; one UAC prompt only if the rule doesn't exist yet).
        try { FirewallHelper.EnsureRule(DaemonManager.DaemonPath); } catch { }

        AppLog.Info($"🖥 Oturum başlatıldı (bu bilgisayar: {ip}, kod: {code})");
        return new HostInfo(code, password, ip.ToString());
    }

    public record JoinTarget(string Ip, ushort Port);

    /// Join a hosted session from a code + password. Returns the decoded target
    /// so the caller can probe reachability for a clear error message.
    public static JoinTarget Join(string code, string password)
    {
        if (!SessionCode.TryDecode(code, out var ip, out var port))
            throw new ArgumentException("Bu kod geçerli görünmüyor. Kontrol edip tekrar dene.");

        return JoinAddress(ip.ToString(), port, password);
    }

    /// Join a host found on the network (or a saved one) — no code needed.
    public static JoinTarget JoinAddress(string ip, ushort port, string password)
    {
        if (string.IsNullOrWhiteSpace(password))
            throw new ArgumentException("Lütfen şifreyi gir.");

        var cfg = ConfigManager.Load();
        cfg.Role = "slave";
        cfg.MasterAddr = ip;
        cfg.MasterPort = port;
        cfg.Password = password.Trim();
        ConfigManager.Save(cfg);

        DaemonManager.Restart();
        AppLog.Info($"🖥 Oturuma katılınıyor ({ip}:{port})");
        return new JoinTarget(ip, port);
    }

    /// Resume a previously saved session (used at login). Only acts if a real
    /// session was saved to disk; never launches a phantom daemon on a fresh
    /// install. Swallows launch errors so the tray always comes up.
    public static bool ResumeIfConfigured()
    {
        if (!File.Exists(ConfigManager.ConfigPath)) return false;

        var cfg = ConfigManager.Load();
        if (cfg.Role != "master" && cfg.Role != "slave") return false;
        if (string.IsNullOrEmpty(cfg.Password)) return false;
        if (cfg.Role == "master")
        {
            RefreshHostAddress(cfg);
            // From here on this session's password is the persistent one.
            var password = Pairing.HostPassword(adopt: cfg.Password);
            if (password != cfg.Password) { cfg.Password = password; ConfigManager.Save(cfg); }
        }

        try
        {
            DaemonManager.Restart();
            AppLog.Info($"Önceki oturum sürdürüldü (rol: {cfg.Role})");
            return true;
        }
        catch (Exception ex)
        {
            AppLog.Error("Önceki oturum sürdürülemedi", ex);
            return false;
        }
    }

    /// If currently hosting, rebuild the shareable code from saved config.
    public static HostInfo? CurrentHostInfo()
    {
        var cfg = ConfigManager.Load();
        if (cfg.Role != "master") return null;
        RefreshHostAddress(cfg);
        if (!IPAddress.TryParse(cfg.MasterAddr, out var ip)) return null;
        return new HostInfo(SessionCode.Encode(ip, cfg.MasterPort), cfg.Password, ip.ToString());
    }

    /// The code embeds the host's LAN IP. A resumed session (next day, new
    /// DHCP lease, other Wi-Fi) kept showing the old IP, so nobody could join.
    /// The master listens on every interface; only the saved address and the
    /// code need to follow the current IP — no daemon restart.
    private static void RefreshHostAddress(PalmSyncConfig cfg)
    {
        var ip = NetworkInfo.GetLanIp();
        if (ip == null || ip.ToString() == cfg.MasterAddr) return;
        AppLog.Info($"Bu bilgisayarın IP adresi değişti ({cfg.MasterAddr} → {ip}); oturum kodu güncellendi");
        cfg.MasterAddr = ip.ToString();
        ConfigManager.Save(cfg);
    }

    /// A new hosting password; paired computers must enter it once again.
    public static HostInfo? RenewHostPassword()
    {
        var password = Pairing.RenewHostPassword();
        var cfg = ConfigManager.Load();
        if (cfg.Role != "master") return null;
        cfg.Password = password;
        ConfigManager.Save(cfg);
        DaemonManager.Restart();
        AppLog.Info("🔑 Yeni oturum şifresi oluşturuldu");
        return CurrentHostInfo();
    }

    /// The joined host moved to another IP (found again by discovery):
    /// point the daemon at the new address without losing the session.
    public static void MoveToHostAddress(string ip, ushort port)
    {
        var cfg = ConfigManager.Load();
        if (cfg.Role != "slave" || (cfg.MasterAddr == ip && cfg.MasterPort == port)) return;
        AppLog.Info($"Ev sahibi bilgisayarın adresi değişti ({cfg.MasterAddr} → {ip}); yeniden bağlanılıyor");
        cfg.MasterAddr = ip;
        cfg.MasterPort = port;
        ConfigManager.Save(cfg);
        DaemonManager.Restart();
    }

    public static (string Ip, ushort Port) CurrentMaster()
    {
        var cfg = ConfigManager.Load();
        return (cfg.MasterAddr, cfg.MasterPort);
    }

    public static string CurrentPassword() => ConfigManager.Load().Password;

    public static string CurrentRole() => ConfigManager.Load().Role;

    public static ushort CurrentIpcPort() => ConfigManager.Load().IpcPort;

    public static void Stop()
    {
        DaemonManager.Stop();
        var cfg = ConfigManager.Load();
        cfg.Role = "off";
        ConfigManager.Save(cfg);
        AppLog.Info("⏹ Oturum sonlandırıldı");
    }
}
