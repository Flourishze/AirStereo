using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Threading;
using System.Threading.Tasks;
using Windows.Media.Control;

namespace AirStereo2.Services;

public sealed class WindowsMediaSessionService : IDisposable
{
	private static WindowsMediaSessionService? _instance;
	private GlobalSystemMediaTransportControlsSessionManager? _manager;
	private GlobalSystemMediaTransportControlsSession? _currentSession;
	private readonly object _lock = new();
	private readonly SemaphoreSlim _mediaCommandGate = new(1, 1);
	private bool _started;
	private bool _disposed;

	public static WindowsMediaSessionService Instance => _instance ?? (_instance = new WindowsMediaSessionService());

	public void Start()
	{
		lock (_lock)
		{
			if (_disposed || _started)
			{
				return;
			}
			_started = true;
		}
		_ = InitializeAsync();
	}

	private async Task InitializeAsync()
	{
		try
		{
			GlobalSystemMediaTransportControlsSessionManager result = await WindowsRuntimeSystemExtensions.AsTask<GlobalSystemMediaTransportControlsSessionManager>(GlobalSystemMediaTransportControlsSessionManager.RequestAsync());
			if (result == (GlobalSystemMediaTransportControlsSessionManager)null)
			{
				return;
			}
			lock (_lock)
			{
				if (_disposed)
				{
					return;
				}
				_manager = result;
				result.CurrentSessionChanged += OnCurrentSessionChanged;
			}
			UpdateCurrentSession(result.GetCurrentSession());
		}
		catch (Exception)
		{
		}
	}

	private void OnCurrentSessionChanged(GlobalSystemMediaTransportControlsSessionManager sender, CurrentSessionChangedEventArgs args)
	{
		try
		{
			UpdateCurrentSession(sender.GetCurrentSession());
		}
		catch (Exception)
		{
		}
	}

	private void UpdateCurrentSession(GlobalSystemMediaTransportControlsSession? session)
	{
		lock (_lock)
		{
			if (_disposed)
			{
				return;
			}
			_currentSession = session;
		}
	}

	public async Task<bool> TryHandleMediaCommandAsync(string logLine)
	{
		if (_disposed || !WindowsMediaKeySimulator.TryParseMediaCommandVerb(logLine, out var command))
		{
			return false;
		}
		await _mediaCommandGate.WaitAsync().ConfigureAwait(continueOnCapturedContext: false);
		try
		{
			if (_disposed)
			{
				return false;
			}
			bool processScoped = SettingsManager.ReadConfig((AppConfig config) => config.CaptureSourceIndex == 2);
			GlobalSystemMediaTransportControlsSession session = ResolveMediaCommandSession(processScoped);
			if (session != (GlobalSystemMediaTransportControlsSession)null)
			{
				try
				{
					TaskAwaiter<bool> taskAwaiter2 = default(TaskAwaiter<bool>);
					bool handled;
					switch (command)
					{
					case WindowsMediaCommand.Play:
					{
						bool result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TryPlayAsync());
						handled = result;
						break;
					}
					case WindowsMediaCommand.Pause:
					{
						bool result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TryPauseAsync());
						handled = result;
						break;
					}
					case WindowsMediaCommand.Toggle:
					{
						GlobalSystemMediaTransportControlsSessionPlaybackInfo playbackInfo = session.GetPlaybackInfo();
						bool result;
						if ((int)((playbackInfo != null) ? new GlobalSystemMediaTransportControlsSessionPlaybackStatus?(playbackInfo.PlaybackStatus) : ((GlobalSystemMediaTransportControlsSessionPlaybackStatus?)null)).GetValueOrDefault() == 4)
						{
							result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TryPauseAsync());
						}
						else
						{
							result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TryPlayAsync());
						}
						handled = result;
						break;
					}
					case WindowsMediaCommand.Next:
						try
						{
							bool result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TrySkipNextAsync());
							handled = result;
						}
						catch
						{
							handled = false;
						}
						if (!handled)
						{
							handled = WindowsMediaKeySimulator.TryHandleMediaCommand(logLine);
						}
						break;
					case WindowsMediaCommand.Previous:
					{
						long posMs = 0L;
						try
						{
							GlobalSystemMediaTransportControlsSessionTimelineProperties timelineProperties = session.GetTimelineProperties();
							if (timelineProperties != (GlobalSystemMediaTransportControlsSessionTimelineProperties)null)
							{
								posMs = (long)timelineProperties.Position.TotalMilliseconds;
							}
						}
						catch
						{
						}
						try
						{
							bool result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TrySkipPreviousAsync());
							handled = result;
							if (handled && posMs > 3000)
							{
								await Task.Delay(100).ConfigureAwait(continueOnCapturedContext: false);
								session.TrySkipPreviousAsync();
							}
						}
						catch
						{
							handled = false;
						}
						if (!handled)
						{
							handled = WindowsMediaKeySimulator.TryHandleMediaCommand(logLine);
						}
						break;
					}
					case WindowsMediaCommand.Stop:
					{
						bool result = await WindowsRuntimeSystemExtensions.AsTask<bool>(session.TryStopAsync());
						handled = result;
						break;
					}
					default:
						handled = false;
						break;
					}
					if (handled)
					{
						return true;
					}
				}
				catch (Exception)
				{
				}
			}
			if (processScoped)
			{
				return false;
			}
			return WindowsMediaKeySimulator.TryHandleMediaCommand(logLine);
		}
		finally
		{
			_mediaCommandGate.Release();
		}
	}

	private GlobalSystemMediaTransportControlsSession? ResolveMediaCommandSession(bool processScoped)
	{
		GlobalSystemMediaTransportControlsSessionManager manager;
		GlobalSystemMediaTransportControlsSession currentSession;
		lock (_lock)
		{
			manager = _manager;
			currentSession = _currentSession;
		}
		if (!processScoped)
		{
			try
			{
				IReadOnlyList<GlobalSystemMediaTransportControlsSession> readOnlyList = ((manager != null) ? manager.GetSessions() : null);
				if (readOnlyList != null)
				{
					GlobalSystemMediaTransportControlsSession val = ((IEnumerable<GlobalSystemMediaTransportControlsSession>)readOnlyList).FirstOrDefault((Func<GlobalSystemMediaTransportControlsSession, bool>)delegate(GlobalSystemMediaTransportControlsSession s)
					{
						//IL_000c: Unknown result type (might be due to invalid IL or missing references)
						//IL_0012: Invalid comparison between Unknown and I4
						GlobalSystemMediaTransportControlsSessionPlaybackInfo playbackInfo = s.GetPlaybackInfo();
						return playbackInfo != null && (int)playbackInfo.PlaybackStatus == 4;
					});
					if (val != (GlobalSystemMediaTransportControlsSession)null)
					{
						return val;
					}
				}
				GlobalSystemMediaTransportControlsSession val2 = ((manager != null) ? manager.GetCurrentSession() : null);
				if (val2 != (GlobalSystemMediaTransportControlsSession)null)
				{
					return val2;
				}
				if (currentSession != (GlobalSystemMediaTransportControlsSession)null)
				{
					return currentSession;
				}
				if (readOnlyList != null)
				{
					return readOnlyList.FirstOrDefault();
				}
			}
			catch (Exception)
			{
			}
			return null;
		}
		try
		{
			var (processName, executablePath) = SettingsManager.ReadConfig((AppConfig config) => (SelectedProcessName: config.SelectedProcessName, SelectedProcessExecutablePath: config.SelectedProcessExecutablePath));
			if (currentSession != (GlobalSystemMediaTransportControlsSession)null && SourceAppMatchesProcessIdentity(currentSession.SourceAppUserModelId, processName, executablePath))
			{
				return currentSession;
			}
			if (manager == (GlobalSystemMediaTransportControlsSessionManager)null)
			{
				return null;
			}
			return ((IEnumerable<GlobalSystemMediaTransportControlsSession>)manager.GetSessions()).FirstOrDefault((Func<GlobalSystemMediaTransportControlsSession, bool>)((GlobalSystemMediaTransportControlsSession session) => SourceAppMatchesProcessIdentity(session.SourceAppUserModelId, processName, executablePath)));
		}
		catch (Exception)
		{
			return null;
		}
	}

	internal static bool SourceAppMatchesProcessIdentity(string? sourceAppUserModelId, string? processName, string? executablePath)
	{
		if (string.IsNullOrWhiteSpace(sourceAppUserModelId))
		{
			return false;
		}
		if (sourceAppUserModelId.IndexOf("ZuneMusic", StringComparison.OrdinalIgnoreCase) >= 0 && ((processName != null && processName.IndexOf("Media.Player", StringComparison.OrdinalIgnoreCase) >= 0) || (executablePath != null && executablePath.IndexOf("Media.Player", StringComparison.OrdinalIgnoreCase) >= 0)))
		{
			return true;
		}
		List<string> list = IdentityTokens(sourceAppUserModelId);
		if (list.Count == 0)
		{
			return false;
		}
		string text;
		try
		{
			text = Path.GetFileNameWithoutExtension(executablePath ?? string.Empty);
		}
		catch
		{
			text = string.Empty;
		}
		string[] array = new string[2]
		{
			processName ?? string.Empty,
			text
		};
		for (int i = 0; i < array.Length; i++)
		{
			List<string> list2 = IdentityTokens(array[i]);
			if (list2.Count == 0 || list2.Count > list.Count)
			{
				continue;
			}
			for (int j = 0; j <= list.Count - list2.Count; j++)
			{
				bool flag = true;
				for (int k = 0; k < list2.Count; k++)
				{
					if (!string.Equals(list[j + k], list2[k], StringComparison.OrdinalIgnoreCase))
					{
						flag = false;
						break;
					}
				}
				if (flag)
				{
					return true;
				}
			}
		}
		return false;
	}

	private static List<string> IdentityTokens(string value)
	{
		char[] separator = value.Where((char character) => !char.IsLetterOrDigit(character)).Distinct().ToArray();
		return value.Split(separator, StringSplitOptions.RemoveEmptyEntries).ToList();
	}

	public void Dispose()
	{
		lock (_lock)
		{
			if (!_disposed)
			{
				_disposed = true;
				_currentSession = null;
				if (_manager != (GlobalSystemMediaTransportControlsSessionManager)null)
				{
					_manager.CurrentSessionChanged -= OnCurrentSessionChanged;
					_manager = null;
				}
			}
		}
	}
}
