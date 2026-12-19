using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text;

namespace AirStereo2.Services;

internal static class DiagnosticsLog
{
    // Use the report's timezone, including when the PC runs in another timezone.
    private static IEnumerable<(DateOnly? Day, string Line)> Read(string path, bool english)
    {
        using var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
        using var reader = new StreamReader(stream, Encoding.UTF8);
        var offset = english ? TimeSpan.Zero : TimeSpan.FromHours(8);
        DateOnly? day = null;
        while (reader.ReadLine() is { } line)
        {
            int end = line.IndexOf(' ');
            if (end >= 19 && line[4] == '-' && line[7] == '-' && line[10] == 'T')
            {
                day = DateTimeOffset.TryParse(line.AsSpan(0, end), CultureInfo.InvariantCulture,
                    DateTimeStyles.AssumeUniversal, out var timestamp)
                    ? DateOnly.FromDateTime(timestamp.ToOffset(offset).DateTime) : null;
            }
            // Continuation lines belong to the preceding record in this file.
            yield return (day, line);
        }
    }

    private static IEnumerable<string> Files(string path) => new[] { path + ".1", path }.Where(File.Exists);

    internal static string[] Dates(string path, bool english) => Files(path)
        .SelectMany(file => Read(file, english))
        .Where(row => row.Day.HasValue)
        .Select(row => row.Day.GetValueOrDefault())
        .Distinct().OrderDescending()
        .Select(date => date.ToString("yyyy-MM-dd", CultureInfo.InvariantCulture)).ToArray();

    internal static string Collect(string path, bool english, DateOnly? selected)
    {
        var result = new StringBuilder();
        foreach (string file in Files(path))
        {
            bool started = false;
            foreach (var row in Read(file, english))
            {
                if (selected.HasValue && row.Day != selected) continue;
                if (!started)
                {
                    result.AppendLine().AppendLine($"==================== {Path.GetFileName(file)} ====================");
                    started = true;
                }
                result.AppendLine(row.Line);
            }
        }
        if (result.Length == 0 && selected.HasValue)
            throw new InvalidOperationException(english
                ? "No logs remain for this date. Choose another date or export all logs."
                : "该日期的日志已不在本机，请重新选择日期或导出全部日志。");
        return result.Length == 0 ? "(no service logs available)" : result.ToString();
    }
}
