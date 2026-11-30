using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace PalmSync.Tray.Services;

/// UI-only preferences (the daemon never reads these).
public class UISettings
{
    /// "system" (follow Windows), "light" or "dark".
    [JsonPropertyName("theme")]
    public string Theme { get; set; } = "system";

    /// The first-run "Sistem kontrolü ve izinler" setup was completed.
    [JsonPropertyName("setup_done")]
    public bool SetupDone { get; set; }

    /// "ask" (show "new version — install"), "auto" (install by itself) or "off".
    [JsonPropertyName("update_mode")]
    public string UpdateMode { get; set; } = "ask";

    /// A version the user chose to skip ("Bu sürümü atla").
    [JsonPropertyName("skipped_version")]
    public string? SkippedVersion { get; set; }

    /// This PC's hosting password, kept between sessions so paired computers
    /// reconnect without typing it again. DPAPI-protected (see Pairing).
    [JsonPropertyName("host_password")]
    public string? HostPassword { get; set; }

    /// Hosts this PC has joined successfully ("Kayıtlı bilgisayarlar").
    [JsonPropertyName("saved_hosts")]
    public List<SavedHost> SavedHosts { get; set; } = new();
}

public class SavedHost
{
    /// The host daemon's node_id — stable, unlike its IP address.
    [JsonPropertyName("node_id")]
    public string NodeId { get; set; } = "";

    [JsonPropertyName("name")]
    public string Name { get; set; } = "";

    [JsonPropertyName("last_ip")]
    public string LastIp { get; set; } = "";

    [JsonPropertyName("port")]
    public ushort Port { get; set; } = 9001;

    /// DPAPI-protected, Base64.
    [JsonPropertyName("password")]
    public string Password { get; set; } = "";

    [JsonPropertyName("last_used")]
    public DateTime LastUsed { get; set; }
}

public static class UISettingsManager
{
    private static readonly JsonSerializerOptions Options = new() { WriteIndented = true };

    private static string SettingsPath =>
        Path.Combine(ConfigManager.ConfigDir, "ui-settings.json");

    public static UISettings Load()
    {
        try
        {
            if (File.Exists(SettingsPath))
                return JsonSerializer.Deserialize<UISettings>(File.ReadAllText(SettingsPath)) ?? new();
        }
        catch { }
        return new();
    }

    public static void Save(UISettings s)
    {
        Directory.CreateDirectory(ConfigManager.ConfigDir);
        File.WriteAllText(SettingsPath, JsonSerializer.Serialize(s, Options));
    }
}
