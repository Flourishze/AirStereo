using System;

namespace AirStereo2.Services;

public sealed class PlaybackLatencySmoother
{
	private const int WindowSize = 5;

	private const int StableDeltaMs = 3;

	private const int RequireConsecutive = 2;

	private const int PendingToleranceMs = 2;

	private int _sampleCount;

	private int? _displayMs;

	private int _pendingDirection;

	private int _pendingCount;

	public int? DisplayMs => _displayMs;

	public int? Add(int rawMs)
	{
		int num = Math.Max(0, rawMs);
		_sampleCount++;
		if (_sampleCount < 3 || !_displayMs.HasValue)
		{
			_displayMs = num;
			_pendingDirection = 0;
			_pendingCount = 0;
			return num;
		}
		int delta = num - _displayMs.Value;
		if (Math.Abs(delta) <= 3)
		{
			_pendingDirection = 0;
			_pendingCount = 0;
			return null;
		}
		int dir = delta > 0 ? 1 : -1;
		if (_pendingDirection == dir)
		{
			_pendingCount++;
		}
		else
		{
			_pendingDirection = dir;
			_pendingCount = 1;
		}
		// Update immediately on large shifts (>= 15 ms) or after 2 consecutive same-direction ticks,
		// so climbing/jittering latency updates live instead of freezing when consecutive samples differ by > 2 ms.
		if (_pendingCount >= 2 || Math.Abs(delta) >= 15)
		{
			int blended = (int)Math.Round(_displayMs.Value * 0.4 + num * 0.6);
			_displayMs = Math.Abs(blended - num) <= 3 ? num : blended;
			_pendingDirection = 0;
			_pendingCount = 0;
			return _displayMs.Value;
		}
		return null;
	}

	public void Reset()
	{
		_sampleCount = 0;
		_displayMs = null;
		_pendingDirection = 0;
		_pendingCount = 0;
	}
}
