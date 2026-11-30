using System.Security.Cryptography;
using System.Text;

namespace PalmSync.Tray.Services;

/// Remembers who we paired with so the code + password are typed only once:
/// the host keeps one password across sessions, the joiner keeps the hosts it
/// joined (password included). Secrets are stored with DPAPI, readable only by
/// this Windows user on this PC.
public static class Pairing
{
    private const int MaxSavedHosts = 10;
    private static readonly object Lock = new();

    // ── Host side ───────────────────────────────────────────

    /// The persistent hosting password; created on first use. `adopt` keeps
    /// the password of a session that was hosted before this existed, so
    /// computers already using it don't have to re-enter anything.
    public static string HostPassword(string? adopt = null)
    {
        lock (Lock)
        {
            var s = UISettingsManager.Load();
            if (Unprotect(s.HostPassword) is { Length: > 0 } existing) return existing;
            // Never adopt the old built-in default or a short password.
            var fresh = adopt != null && IsStrongEnough(adopt) ? adopt : GeneratePassword();
            s.HostPassword = Protect(fresh);
            UISettingsManager.Save(s);
            return fresh;
        }
    }

    public const int MinPasswordLength = 8;

    /// Long enough, and not the default every installation used to start with.
    public static bool IsStrongEnough(string? password) =>
        password != null && password.Trim().Length >= MinPasswordLength
        && !string.Equals(password.Trim(), "palmsync", StringComparison.OrdinalIgnoreCase);

    /// A password chosen in Settings becomes the persistent hosting password.
    public static void SetHostPassword(string password)
    {
        lock (Lock)
        {
            var s = UISettingsManager.Load();
            s.HostPassword = Protect(password.Trim());
            UISettingsManager.Save(s);
        }
    }

    /// New password: every paired computer must enter it once again.
    public static string RenewHostPassword()
    {
        lock (Lock)
        {
            var fresh = GeneratePassword();
            var s = UISettingsManager.Load();
            s.HostPassword = Protect(fresh);
            UISettingsManager.Save(s);
            return fresh;
        }
    }

    // ── Joiner side ─────────────────────────────────────────

    public static List<SavedHost> SavedHosts()
    {
        lock (Lock) return UISettingsManager.Load().SavedHosts.OrderByDescending(h => h.LastUsed).ToList();
    }

    public static SavedHost? Find(string nodeId) =>
        SavedHosts().FirstOrDefault(h => h.NodeId == nodeId);

    public static string? PasswordFor(SavedHost host) => Unprotect(host.Password);

    public static void Remember(string nodeId, string name, string ip, ushort port, string password)
    {
        lock (Lock)
        {
            var s = UISettingsManager.Load();
            s.SavedHosts.RemoveAll(h => h.NodeId == nodeId);
            s.SavedHosts.Insert(0, new SavedHost
            {
                NodeId = nodeId, Name = name, LastIp = ip, Port = port,
                Password = Protect(password), LastUsed = DateTime.Now,
            });
            s.SavedHosts = s.SavedHosts.OrderByDescending(h => h.LastUsed).Take(MaxSavedHosts).ToList();
            UISettingsManager.Save(s);
        }
    }

    public static void UpdateAddress(string nodeId, string ip, ushort port)
    {
        lock (Lock)
        {
            var s = UISettingsManager.Load();
            var h = s.SavedHosts.FirstOrDefault(x => x.NodeId == nodeId);
            if (h == null || (h.LastIp == ip && h.Port == port)) return;
            h.LastIp = ip;
            h.Port = port;
            UISettingsManager.Save(s);
        }
    }

    public static void Forget(string nodeId)
    {
        lock (Lock)
        {
            var s = UISettingsManager.Load();
            if (s.SavedHosts.RemoveAll(h => h.NodeId == nodeId) > 0) UISettingsManager.Save(s);
        }
    }

    // ── Helpers ─────────────────────────────────────────────

    // 8 chars, unambiguous alphabet (no 0/O/1/I/L)
    public static string GeneratePassword()
    {
        const string alphabet = "ABCDEFGHJKMNPQRSTUVWXYZ23456789";
        // GetInt32 is uniform (b % 31 slightly favoured the first letters).
        return new string(Enumerable.Range(0, 8).Select(_ => alphabet[RandomNumberGenerator.GetInt32(alphabet.Length)]).ToArray());
    }

    private static string Protect(string secret) =>
        Convert.ToBase64String(ProtectedData.Protect(Encoding.UTF8.GetBytes(secret), null, DataProtectionScope.CurrentUser));

    private static string? Unprotect(string? stored)
    {
        if (string.IsNullOrEmpty(stored)) return null;
        try
        {
            return Encoding.UTF8.GetString(ProtectedData.Unprotect(Convert.FromBase64String(stored), null, DataProtectionScope.CurrentUser));
        }
        catch
        {
            return null;   // copied from another user/PC — ask again
        }
    }
}
