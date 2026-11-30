using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;

namespace PalmSync.Tray.Services;

public record DiscoveredHost(string NodeId, string Name, string Ip, ushort Port, string Version);

/// Finds PalmSync hosts on the local network. The joiner broadcasts a query
/// on UDP 9001; a hosting daemon answers by unicast (brain/src/discovery.rs).
/// Only outgoing traffic on this side, so no firewall rule is needed here —
/// Windows lets the unicast answers to our broadcast back in.
public static class Discovery
{
    public const ushort Port = 9001;
    private static readonly byte[] Query = Encoding.ASCII.GetBytes("PALMSYNC_DISCOVER_V1");
    /// Answers are unauthenticated (anyone on the network can send one): keep
    /// the list short and the names plain. Who a host really is, is proven
    /// later by the password handshake.
    private const int MaxHosts = 16;
    private const int MaxNameLength = 40;

    /// Broadcast on every LAN interface and collect answers for `timeout`.
    /// With `onlyIp`, ask that one address (unicast) instead.
    public static async Task<List<DiscoveredHost>> FindAsync(TimeSpan timeout, string? onlyIp = null)
    {
        var found = new Dictionary<string, DiscoveredHost>();
        try
        {
            using var udp = new UdpClient(new IPEndPoint(IPAddress.Any, 0)) { EnableBroadcast = true };
            foreach (var target in Targets(onlyIp))
            {
                try { await udp.SendAsync(Query, Query.Length, new IPEndPoint(target, Port)); }
                catch (SocketException) { /* interface went away */ }
            }

            using var cts = new CancellationTokenSource(timeout);
            while (!cts.IsCancellationRequested)
            {
                UdpReceiveResult r;
                try { r = await udp.ReceiveAsync(cts.Token); }
                catch (OperationCanceledException) { break; }
                catch (SocketException) { continue; }   // ICMP unreachable from a non-host

                // A host with several adapters may answer from each of them
                // (e.g. WSL / Hyper-V 172.x): keep its most LAN-like address.
                if (Parse(r.Buffer, r.RemoteEndPoint.Address) is { } host
                    && (found.ContainsKey(host.NodeId) || found.Count < MaxHosts)
                    && (!found.TryGetValue(host.NodeId, out var seen) || LanRank(host.Ip) < LanRank(seen.Ip)))
                    found[host.NodeId] = host;
            }
        }
        catch (Exception ex)
        {
            AppLog.Debug("Yakındaki bilgisayarlar aranamadı: " + ex.Message);
        }
        return found.Values.OrderBy(h => h.Name).ToList();
    }

    private static int LanRank(string ip) =>
        ip.StartsWith("192.168.") ? 0 : ip.StartsWith("10.") ? 1 : ip.StartsWith("172.") ? 3 : 2;

    internal static DiscoveredHost? Parse(byte[] data, IPAddress from)
    {
        try
        {
            using var doc = JsonDocument.Parse(data);
            var root = doc.RootElement;
            if (!root.TryGetProperty("palmsync", out var kind) || kind.GetString() != "host") return null;
            var nodeId = root.GetProperty("node_id").GetString();
            if (string.IsNullOrWhiteSpace(nodeId) || nodeId.Length > 128
                || !nodeId.All(c => char.IsAsciiLetterOrDigit(c) || c is '-' or '_')) return null;
            var name = root.TryGetProperty("name", out var n) ? CleanName(n.GetString()) : null;
            var port = root.TryGetProperty("port", out var p) && p.TryGetUInt16(out var pv) ? pv : Port;
            var version = root.TryGetProperty("version", out var v) ? v.GetString() ?? "" : "";
            var ip = from.IsIPv4MappedToIPv6 ? from.MapToIPv4() : from;
            return new DiscoveredHost(nodeId, string.IsNullOrWhiteSpace(name) ? ip.ToString() : name, ip.ToString(), port, version);
        }
        catch
        {
            return null;
        }
    }

    /// Printable, single-line, short; invisible / direction characters removed.
    private static string? CleanName(string? name)
    {
        if (name == null) return null;
        var clean = new string(name.Where(c => !char.IsControl(c)
            && System.Globalization.CharUnicodeInfo.GetUnicodeCategory(c) != System.Globalization.UnicodeCategory.Format).ToArray()).Trim();
        return clean.Length > MaxNameLength ? clean[..MaxNameLength] : clean;
    }

    /// 255.255.255.255 often leaves only through one adapter, so also send the
    /// directed broadcast (e.g. 192.168.1.255) of every active IPv4 network.
    private static IEnumerable<IPAddress> Targets(string? onlyIp)
    {
        if (onlyIp != null)
        {
            if (IPAddress.TryParse(onlyIp, out var ip)) yield return ip;
            yield break;
        }
        yield return IPAddress.Broadcast;
        foreach (var nic in NetworkInterface.GetAllNetworkInterfaces())
        {
            if (nic.OperationalStatus != OperationalStatus.Up
                || nic.NetworkInterfaceType == NetworkInterfaceType.Loopback) continue;
            foreach (var ua in nic.GetIPProperties().UnicastAddresses)
            {
                if (ua.Address.AddressFamily != AddressFamily.InterNetwork || ua.IPv4Mask == null) continue;
                var addr = ua.Address.GetAddressBytes();
                var mask = ua.IPv4Mask.GetAddressBytes();
                var bcast = new byte[4];
                for (int i = 0; i < 4; i++) bcast[i] = (byte)(addr[i] | ~mask[i]);
                yield return new IPAddress(bcast);
            }
        }
    }
}
