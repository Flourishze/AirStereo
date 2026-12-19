using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.RegularExpressions;

namespace AirStereo2.Services;

// One instance per complete export, including both generations of service.log.
internal sealed class DiagnosticsRedactor
{
    private readonly Dictionary<string, Dictionary<string, string>> aliases = new();

    private string Alias(string kind, string value)
    {
        if (string.IsNullOrWhiteSpace(value)) return "";
        if (!aliases.TryGetValue(kind, out var map))
            aliases[kind] = map = new(StringComparer.OrdinalIgnoreCase);
        if (!map.TryGetValue(value, out string? label))
            map[value] = label = kind + "-" + (map.Count + 1).ToString("D2", CultureInfo.InvariantCulture);
        return label;
    }

    // Keep user-defined names and TXT values inside their own field, even if they
    // contain a line break or a separator used by the diagnostic text format.
    internal static string Field(string? value) => (value ?? "").Replace('\r', ' ').Replace('\n', ' ')
        .Replace(';', '；').Replace('|', '｜').Replace(": ", "： ");

    private static Regex Pattern(string pattern) => new(pattern,
        RegexOptions.CultureInvariant | RegexOptions.IgnoreCase | RegexOptions.Compiled, TimeSpan.FromSeconds(1));

    private static readonly Regex Header = Pattern(@"^Device: (.*) \| Model=");
    private static readonly Regex Projection = Pattern(@"^(.+): (?=service=(?:RAOP|AirPlay);|airplay-record=)");
    private static readonly Regex Discovery = Pattern(@"^(.+)(\._(?:airplay|raop)\._tcp\.local\.?): ");
    private static readonly Regex DiscoveryField = Pattern(@"\b(gpn|evidence-source|gid|pgid|tsid)=([^;]*)");
    private static readonly Regex DnsEscape = Pattern(@"\\([0-9]{3,5})");
    private static readonly Regex RaopPrefix = Pattern(@"^([0-9a-f]{12})@");
    private const string Mac = @"(?:[0-9a-f]{2}[:-]){5}[0-9a-f]{2}|[0-9a-f]{12}|(?:[0-9a-f]{4}\.){2}[0-9a-f]{4}";
    private static readonly Regex MacAddress = Pattern($@"(?<![a-z0-9])(?:{Mac})(?![a-z0-9])");
    private static readonly Regex PairingIdentity = Pattern(@"(HAP (?:Pair-Verify(?: failed)?|pairing credential) for \S+ \()(.+?)(?=\)(?: to |: |$))|(Failed to persist pairing for )(.+?)(?=: )");
    private static readonly Regex UniqueId = Pattern(@"(?<![0-9a-f])(?:[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}|[0-9a-f]{32})(?![0-9a-f])");
    private static readonly Regex ClockId = Pattern("""(\b(?:grandmaster|GM)"?\s*[:=]\s*"?|Remote GM \S+ \()([0-9a-f]{16})\b""");
    private const string V4 = @"(?:[0-9]{1,3}\.){3}[0-9]{1,3}";
    private static readonly Regex Ipv4 = Pattern($@"(?<![a-z0-9]){V4}(?![a-z0-9])");
    private static readonly Regex Ipv6 = Pattern(@"(?<![a-z0-9_])(?:[a-f0-9]{0,4}:){2,8}(?:" + V4 + @"|[a-f0-9]{0,4})(?:%[a-z0-9_.-]+)?(?![a-z0-9_:])");
    private static readonly Regex Version = Pattern("""(?:version|backend build|windows nt|AirStereo2(?:\.Engine)?|\bv)"?\s*[:=#]?\s*"?$""");
    private static readonly Regex LocalHost = Pattern(@"(?<![.\w-])[\w-]+(?:\.[\w-]+)*(?<!\._tcp)\.local\b");
    private static readonly Regex EmbeddedImage = Pattern(@"data:image/[^,\s]+,[^\s""']+");
    private static readonly Regex PathHeader = Pattern(@"^((?:App (?:base|data) directory|Backend (?:log )?path): ).*$");
    private static readonly Regex FilePath = Pattern("""(?:\b[a-z]:[\\/]|\\\\[^\\]+\\)[^"|;\r\n]*?(?='(?:[\s,;)]|$)|["|;]|$)""");
    private static readonly Regex Capture = Pattern(@"(Capture device requested: |Selected requested WASAPI render device: |SET_CAPTURE DEVICE ).+$");
    private static readonly Regex CaptureFailure = Pattern(@"(Requested WASAPI device )'.*'(?= not found)");
    private static readonly Regex PrivateCommand = Pattern(@"(\bCommand:\s*(?:PASSWORD|PIN|METADATA|ARTWORK)\b|\b(?:DEVICE_HINT|NOW_PLAYING)\b(?=\s)|^(?:PASSWORD|PIN)\b(?=\s)|\bAuthorization\s*[:=]).*$");
    private static readonly Regex Sensitive = Pattern("""
        (?ix) (?<prefix> \b (?<key>
          (?:device|speaker|receiver|group|instance|friendly|display)[_ -]?name|name|device(?=["']?\s*=|["']\s*:)|
          (?:device|stable|hardware)[_ -]?id|serial(?:[_ -]?number)?|uuid|
          (?:windows[_ -]?)?user(?:[_ -]?name)?|computer(?:[_ -]?name)?|machine(?:[_ -]?name)?|host(?:[_ -]?name)?|pc|
          (?:wi[-_ ]?fi[_ -]?)?(?:ssid|network[_ -]?name)|wi[-_ ]?fi(?:[_ -]?name)?|
          (?:access[_ -]?)?password|pw|passphrase|pin|passcode|pair(?:ing)?[_ -]?(?:pin|code)|authorization|
          (?:(?:private|public|session|shared|pairing|api|encryption|signing|homekit[_ -]?public)[_ -]?)?key|pk|(?:shared[_ -]?)?secret|(?:access[_ -]?|refresh[_ -]?)?token|
          (?:track|song)(?:[_ -]?(?:title|name))?|title|artist|album(?:[_ -]?artist)?|(?:cover(?:[_ -]?art)?|artwork)(?:[_ -]?(?:url|data|base64|bytes))?|now[_ -]?playing|metadata
        ) ["']? \s* [:=] \s*)
        (?<value> "(?:[^"\\]|\\.)*" | '(?:[^'\\]|\\.)*' | .*? (?=
            [,;|\s]\s*(?:(?:pairing|shared|private|public|api|device|computer|access|wi-?fi|network)\s+)?[\w-]+\s*[:=] | $ ) )
        """);

    private string MacLabel(string raw) => Alias("MAC", string.Concat(raw.Where(char.IsAsciiHexDigit)));

    private string Device(string name)
    {
        Match prefix = RaopPrefix.Match(name);
        string mac = prefix.Success ? MacLabel(prefix.Groups[1].Value) + "@" : "";
        string decoded = DnsEscape.Replace(name[prefix.Length..], m =>
            ushort.TryParse(m.Groups[1].Value, out ushort code) ? ((char)code).ToString() : m.Value);
        return mac + Alias("Device", decoded.Trim());
    }

    private string Identifier(string value)
    {
        if (Guid.TryParse(value, out Guid id)) return Alias("UUID", id.ToString("N"));
        if (MacAddress.Match(value) is { Success: true } mac && mac.Length == value.Length) return MacLabel(value);
        if (value.Contains('.') && IPAddress.TryParse(value, out var ip)) return Alias("Device-IP", ip.ToString());
        return Alias("ID", value);
    }

    private string DiscoveryValue(Match m)
    {
        string key = m.Groups[1].Value, value = m.Groups[2].Value;
        string result = key.ToLowerInvariant() switch
        {
            "gpn" => Device(value),
            "evidence-source" => Device(value.Split("._", 2)[0]),
            // AirPlay group IDs can contain two UUIDs separated by a numeric role.
            "gid" or "pgid" => string.Join('+', value.Split('+').Select((v, i) =>
                i == 1 && byte.TryParse(v, out _) ? v : Identifier(v))),
            _ => Identifier(value)
        };
        return key + "=" + result;
    }

    private string SensitiveValue(Match m)
    {
        string key = m.Groups["key"].Value.ToLowerInvariant();
        string raw = m.Groups["value"].Value;
        string value = raw.Trim('"', '\'');
        if (key is "pw" or "pin" && bool.TryParse(raw, out _)) return m.Value;
        if (key is "host" or "device" && value.Split(',').All(v =>
            (v.Contains('.') || v.Contains(':')) && IPEndPoint.TryParse(v.Trim(), out _))) return m.Value;
        string replacement = key switch
        {
            // The AirPlay GET /info log calls the device identifier "key".
            "key" when value.EndsWith(')') => Identifier(value[..^1]) + ")",
            "device" => Device(value),
            _ when key.EndsWith("id") && !key.Contains("ssid") || key.StartsWith("serial") => Identifier(value),
            _ when key.Contains("user") => "<User>",
            _ when key.StartsWith("host") || key.StartsWith("computer") || key.StartsWith("machine") || key == "pc" => "<PC>",
            _ when key.Contains("ssid") || key.StartsWith("wi") || key.StartsWith("network") => "<WiFi>",
            _ when key.EndsWith("name") && !key.StartsWith("track") && !key.StartsWith("song") => Device(value),
            _ => "<redacted>"
        };
        if (raw.Length >= 2 && raw[0] is '"' or '\'' && raw[^1] == raw[0]) replacement = raw[0] + replacement + raw[0];
        return m.Groups["prefix"].Value + replacement;
    }

    private string Line(string line)
    {
        if (line.Length == 0) return line;
        if (PathHeader.IsMatch(line)) return PathHeader.Replace(line, "$1<AppDir>");
        if (line.Contains(" | Model=", StringComparison.OrdinalIgnoreCase))
            line = Header.Replace(line, m => "Device: " + Device(m.Groups[1].Value) + " | Model=");
        if (line.Contains(';') || line.Contains("._tcp.local", StringComparison.OrdinalIgnoreCase))
        {
            line = Projection.Replace(line, m => Device(m.Groups[1].Value) + ": ");
            line = Discovery.Replace(line, m => Device(m.Groups[1].Value) + m.Groups[2].Value + ": ");
        }
        line = PrivateCommand.Replace(line, "$1 <redacted>");
        line = EmbeddedImage.Replace(line, "<redacted>");
        line = Capture.Replace(line, "$1<CaptureDevice>");
        line = CaptureFailure.Replace(line, "$1'<CaptureDevice>'");
        line = PairingIdentity.Replace(line, m => m.Groups[1].Success
            ? m.Groups[1].Value + Identifier(m.Groups[2].Value)
            : m.Groups[3].Value + Identifier(m.Groups[4].Value));
        line = DiscoveryField.Replace(line, DiscoveryValue);
        line = Sensitive.Replace(line, SensitiveValue);
        line = FilePath.Replace(line, "<AppDir>");
        line = LocalHost.Replace(line, m => Alias("Host", m.Value));
        line = ClockId.Replace(line, m => m.Groups[1].Value + Alias("Clock", m.Groups[2].Value));
        line = UniqueId.Replace(line, m => Identifier(m.Value));
        line = Ipv6.Replace(line, m => {
            if (!IPAddress.TryParse(m.Value.Split('%')[0], out var ip) || ip.AddressFamily != AddressFamily.InterNetworkV6)
                return m.Value;
            return Alias("Device-IP", ip.IsIPv4MappedToIPv6 ? ip.MapToIPv4().ToString() : ip.ToString());
        });
        line = MacAddress.Replace(line, m => MacLabel(m.Value));
        line = Ipv4.Replace(line, m => !Version.IsMatch(line[..m.Index]) && IPAddress.TryParse(m.Value, out var ip)
            ? Alias("Device-IP", ip.ToString()) : m.Value);
        return line;
    }

    internal static string Redact(string? report)
    {
        if (string.IsNullOrEmpty(report)) return "";
        var redactor = new DiagnosticsRedactor();
        var output = new StringBuilder(report.Length);
        using var input = new StringReader(report);
        while (input.ReadLine() is { } line)
        {
            output.Append(redactor.Line(line));
            if (input.Peek() >= 0 || report[^1] is '\r' or '\n') output.AppendLine();
        }
        string result = output.ToString();
        foreach (var (text, alias) in new[] { (Environment.MachineName, "<PC>"), (Environment.UserName, "<User>") })
            if (text.Length != 0)
                result = Pattern(@"(?<![\w])" + Regex.Escape(text) + @"(?![\w])").Replace(result, alias);
        return result;
    }
}
