"""Audio device enumeration, DirectShow helpers, and Windows WASAPI loopback capture."""

from __future__ import annotations

import ctypes
from ctypes import wintypes
from dataclasses import dataclass
import logging
import os
import re
import subprocess
import sys
import threading
import time
from typing import Any
import uuid

from quickclip.paths import resolve_ffmpeg_path

logger = logging.getLogger(__name__)

_CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0

_INLINE_DEVICE_RE = re.compile(r'"([^"]+)"\s*\((audio|video)\)\s*$', re.IGNORECASE)
_ALT_NAME_RE = re.compile(r'Alternative name\s+"([^"]+)"', re.IGNORECASE)
_QUOTED_NAME_RE = re.compile(r'"([^"]+)"')


@dataclass(frozen=True)
class AudioDevice:
    """Descriptor for an audio capture device discovered via FFmpeg DirectShow."""

    name: str
    alternative_name: str | None = None

    @property
    def dshow_spec(self) -> str:
        """Return the ``audio=...`` input string accepted by FFmpeg ``-f dshow``."""
        target = self.alternative_name or self.name
        return f"audio={target}"


def parse_dshow_audio_devices(output: str) -> list[AudioDevice]:
    """Parse DirectShow audio devices from FFmpeg ``-list_devices true`` output.

    Supports both FFmpeg 5+/9.x inline ``"Name" (audio)`` lines and legacy
    section-based ``DirectShow audio devices`` output.
    """
    if not output:
        return []

    devices: list[AudioDevice] = []
    seen_keys: set[str] = set()
    in_audio_section = False
    pending_name: str | None = None
    pending_alt: str | None = None

    def _flush_pending() -> None:
        nonlocal pending_name, pending_alt
        if pending_name is not None:
            key = pending_alt or pending_name
            if key not in seen_keys:
                seen_keys.add(key)
                devices.append(AudioDevice(name=pending_name, alternative_name=pending_alt))
        pending_name = None
        pending_alt = None

    for raw_line in output.splitlines():
        line = raw_line.strip()
        if not line:
            continue

        lower = line.lower()
        if "directshow audio devices" in lower:
            _flush_pending()
            in_audio_section = True
            continue
        if "directshow video devices" in lower or "error opening input" in lower:
            _flush_pending()
            in_audio_section = False
            continue

        alt_match = _ALT_NAME_RE.search(line)
        if alt_match:
            if pending_name is not None:
                pending_alt = alt_match.group(1)
                _flush_pending()
            continue

        inline_match = _INLINE_DEVICE_RE.search(line)
        if inline_match:
            _flush_pending()
            dev_name, dev_kind = inline_match.group(1), inline_match.group(2).lower()
            if dev_kind == "audio":
                pending_name = dev_name
            continue

        if in_audio_section and "could not enumerate" not in lower:
            quoted = _QUOTED_NAME_RE.search(line)
            if quoted:
                _flush_pending()
                pending_name = quoted.group(1)

    _flush_pending()
    return devices


def list_audio_devices(
    ffmpeg_path: str = "ffmpeg",
    timeout_sec: float = 5.0,
) -> list[AudioDevice]:
    """Enumerate available DirectShow audio devices using FFmpeg.

    Returns an empty list if enumeration fails or no audio devices exist.
    """
    resolved_ffmpeg = resolve_ffmpeg_path(ffmpeg_path)
    cmd = [
        resolved_ffmpeg,
        "-hide_banner",
        "-f",
        "dshow",
        "-list_devices",
        "true",
        "-i",
        "dummy",
    ]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_sec,
            creationflags=_CREATE_NO_WINDOW,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        logger.debug("DirectShow audio enumeration failed: %s", exc)
        return []

    combined = "\n".join(part for part in (proc.stderr, proc.stdout) if part)
    return parse_dshow_audio_devices(combined)


def probe_audio_device(
    device_spec: str,
    ffmpeg_path: str = "ffmpeg",
    timeout_sec: float = 3.0,
) -> bool:
    """Verify via a short FFmpeg dry-run that ``device_spec`` can be opened."""
    resolved_ffmpeg = resolve_ffmpeg_path(ffmpeg_path)
    normalized = device_spec if device_spec.startswith("audio=") else f"audio={device_spec}"
    cmd = [
        resolved_ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "dshow",
        "-i",
        normalized,
        "-t",
        "0.05",
        "-f",
        "null",
        "-",
    ]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_sec,
            creationflags=_CREATE_NO_WINDOW,
        )
        return proc.returncode == 0
    except (OSError, subprocess.SubprocessError) as exc:
        logger.debug("Audio device probe failed for %r: %s", normalized, exc)
        return False


def resolve_audio_input(
    capture_audio: bool,
    audio_device: str | None = None,
    ffmpeg_path: str = "ffmpeg",
    *,
    validate: bool = True,
) -> str | None:
    """Resolve an FFmpeg DirectShow ``audio=...`` input string, or ``None`` if unavailable.

    Gracefully returns ``None`` (degrading to video-only ``has_audio=False``) when
    ``capture_audio`` is False, no devices are available, or the requested device
    cannot be resolved or opened.
    """
    if not capture_audio:
        return None

    resolved_ffmpeg = resolve_ffmpeg_path(ffmpeg_path)
    devices = list_audio_devices(ffmpeg_path=resolved_ffmpeg)
    requested = audio_device.strip() if isinstance(audio_device, str) else ""

    if requested and requested.lower() not in {"auto", "default"}:
        lookup = requested[len("audio=") :] if requested.startswith("audio=") else requested
        lookup_lower = lookup.lower()

        matched_spec: str | None = None
        for dev in devices:
            if (
                dev.name.lower() == lookup_lower
                or (dev.alternative_name and dev.alternative_name.lower() == lookup_lower)
            ):
                matched_spec = dev.dshow_spec
                break

        if matched_spec is None:
            # If enumeration returned devices and none matched, still try validating
            # an explicit spec only when requested directly; otherwise degrade safely.
            candidate_spec = f"audio={lookup}"
            if validate and probe_audio_device(candidate_spec, ffmpeg_path=resolved_ffmpeg):
                return candidate_spec
            logger.warning(
                "Configured audio device %r was not found or is unusable; "
                "falling back to video-only capture.",
                audio_device,
            )
            return None

        if not validate or probe_audio_device(matched_spec, ffmpeg_path=resolved_ffmpeg):
            return matched_spec

        logger.warning(
            "Audio device %r failed FFmpeg dry-run probe; falling back to video-only.",
            matched_spec,
        )
        return None

    if not devices:
        logger.info("No DirectShow audio devices found; falling back to video-only capture.")
        return None

    for dev in devices:
        spec = dev.dshow_spec
        if not validate or probe_audio_device(spec, ffmpeg_path=resolved_ffmpeg):
            return spec

    logger.warning(
        "Enumerated %d audio device(s) but none could be opened; falling back to video-only.",
        len(devices),
    )
    return None


@dataclass(frozen=True)
class LoopbackDeviceInfo:
    """Descriptor for a Windows WASAPI loopback endpoint capturing speaker output."""

    index: int
    name: str
    sample_rate: int
    channels: int


def probe_system_audio_loopback() -> LoopbackDeviceInfo | None:
    """Return the default Windows WASAPI loopback output endpoint, or ``None`` if unavailable."""
    if sys.platform != "win32":
        return None
    try:
        import pyaudiowpatch as pyaudio
    except Exception as exc:
        logger.debug("pyaudiowpatch unavailable (%s); system audio loopback disabled.", exc)
        return None

    pa: Any = None
    try:
        pa = pyaudio.PyAudio()
        info = pa.get_default_wasapi_loopback()
        if not isinstance(info, dict):
            return None
        index = int(info["index"])
        name = str(info.get("name") or "System Audio Loopback").strip() or "System Audio Loopback"
        sample_rate = max(8000, int(round(float(info.get("defaultSampleRate") or 48000))))
        channels = max(1, int(info.get("maxInputChannels") or 2))
        return LoopbackDeviceInfo(
            index=index,
            name=name,
            sample_rate=sample_rate,
            channels=channels,
        )
    except Exception as exc:
        logger.info("Default WASAPI loopback endpoint unavailable: %s", exc)
        return None
    finally:
        if pa is not None:
            try:
                pa.terminate()
            except Exception:
                pass


if sys.platform == "win32":

    class _OVERLAPPED(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_size_t),
            ("InternalHigh", ctypes.c_size_t),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    def _load_kernel32() -> Any:
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CreateNamedPipeW.argtypes = [
            wintypes.LPCWSTR,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            ctypes.c_void_p,
        ]
        k32.CreateNamedPipeW.restype = wintypes.HANDLE

        k32.ConnectNamedPipe.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
        k32.ConnectNamedPipe.restype = wintypes.BOOL

        k32.WriteFile.argtypes = [
            wintypes.HANDLE,
            ctypes.c_void_p,
            wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD),
            ctypes.POINTER(_OVERLAPPED),
        ]
        k32.WriteFile.restype = wintypes.BOOL

        k32.CreateEventW.argtypes = [
            ctypes.c_void_p,
            wintypes.BOOL,
            wintypes.BOOL,
            wintypes.LPCWSTR,
        ]
        k32.CreateEventW.restype = wintypes.HANDLE

        k32.ResetEvent.argtypes = [wintypes.HANDLE]
        k32.ResetEvent.restype = wintypes.BOOL

        k32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        k32.WaitForSingleObject.restype = wintypes.DWORD

        k32.GetOverlappedResult.argtypes = [
            wintypes.HANDLE,
            ctypes.POINTER(_OVERLAPPED),
            ctypes.POINTER(wintypes.DWORD),
            wintypes.BOOL,
        ]
        k32.GetOverlappedResult.restype = wintypes.BOOL

        k32.CancelIoEx.argtypes = [wintypes.HANDLE, ctypes.POINTER(_OVERLAPPED)]
        k32.CancelIoEx.restype = wintypes.BOOL

        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        k32.CloseHandle.restype = wintypes.BOOL
        return k32

    _KERNEL32: Any = _load_kernel32()
else:  # pragma: no cover - non-Windows stub
    _OVERLAPPED = Any  # type: ignore[misc, assignment]
    _KERNEL32 = None

_PIPE_ACCESS_OUTBOUND = 0x00000002
_FILE_FLAG_OVERLAPPED = 0x40000000
_PIPE_TYPE_BYTE = 0x00000000
_PIPE_READMODE_BYTE = 0x00000000
_PIPE_WAIT = 0x00000000
_INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value if sys.platform == "win32" else -1
_ERROR_IO_PENDING = 997
_ERROR_PIPE_CONNECTED = 535
_WAIT_OBJECT_0 = 0
_WAIT_TIMEOUT = 258


class Win32AudioNamedPipe:
    """Overlapped outbound Win32 named pipe for non-deadlocking PCM audio streaming."""

    def __init__(self, pipe_name: str | None = None) -> None:
        if sys.platform != "win32" or _KERNEL32 is None:
            raise RuntimeError("Win32AudioNamedPipe is only supported on Windows.")

        self._name = pipe_name or rf"\\.\pipe\quickclip_audio_{os.getpid()}_{uuid.uuid4().hex}"
        self._state_lock = threading.Lock()
        self._io_lock = threading.Lock()
        self._closed = False
        self._connected = False
        self._pipe_handle: Any = None
        self._event_handle: Any = None

        pipe_handle = _KERNEL32.CreateNamedPipeW(
            self._name,
            _PIPE_ACCESS_OUTBOUND | _FILE_FLAG_OVERLAPPED,
            _PIPE_TYPE_BYTE | _PIPE_READMODE_BYTE | _PIPE_WAIT,
            1,
            65536,
            65536,
            0,
            None,
        )
        if not pipe_handle or pipe_handle == _INVALID_HANDLE_VALUE:
            err = ctypes.get_last_error()
            raise OSError(err, f"CreateNamedPipeW failed for {self._name}: WinError {err}")

        event_handle = _KERNEL32.CreateEventW(None, True, False, None)
        if not event_handle or event_handle == _INVALID_HANDLE_VALUE:
            err = ctypes.get_last_error()
            _KERNEL32.CloseHandle(pipe_handle)
            raise OSError(err, f"CreateEventW failed for {self._name}: WinError {err}")

        self._pipe_handle = pipe_handle
        self._event_handle = event_handle

    @property
    def name(self) -> str:
        """Return the Win32 named pipe path (e.g. ``\\\\.\\pipe\\...``)."""
        return self._name

    def _wait_overlapped(
        self,
        pipe_handle: Any,
        event_handle: Any,
        ov: _OVERLAPPED,
        stop_event: threading.Event,
        timeout_sec: float,
    ) -> tuple[bool, int]:
        deadline = time.monotonic() + max(0.05, float(timeout_sec))
        while True:
            if self._closed or stop_event.is_set():
                _KERNEL32.CancelIoEx(pipe_handle, ctypes.byref(ov))
                transferred = wintypes.DWORD(0)
                _KERNEL32.GetOverlappedResult(pipe_handle, ctypes.byref(ov), ctypes.byref(transferred), True)
                return False, 0

            wait_rc = _KERNEL32.WaitForSingleObject(event_handle, 30)
            if wait_rc == _WAIT_OBJECT_0:
                transferred = wintypes.DWORD(0)
                ok = bool(
                    _KERNEL32.GetOverlappedResult(
                        pipe_handle,
                        ctypes.byref(ov),
                        ctypes.byref(transferred),
                        False,
                    )
                )
                return ok, int(transferred.value)
            if wait_rc != _WAIT_TIMEOUT:
                _KERNEL32.CancelIoEx(pipe_handle, ctypes.byref(ov))
                transferred = wintypes.DWORD(0)
                _KERNEL32.GetOverlappedResult(pipe_handle, ctypes.byref(ov), ctypes.byref(transferred), True)
                return False, 0
            if time.monotonic() >= deadline:
                _KERNEL32.CancelIoEx(pipe_handle, ctypes.byref(ov))
                transferred = wintypes.DWORD(0)
                _KERNEL32.GetOverlappedResult(pipe_handle, ctypes.byref(ov), ctypes.byref(transferred), True)
                return False, 0

    def connect(self, stop_event: threading.Event, timeout_sec: float = 5.0) -> bool:
        """Wait for FFmpeg to open the read side of the pipe, cancelling cleanly on stop."""
        with self._io_lock:
            with self._state_lock:
                if self._closed or self._pipe_handle is None or self._event_handle is None:
                    return False
                if self._connected:
                    return True
                pipe_handle = self._pipe_handle
                event_handle = self._event_handle

            _KERNEL32.ResetEvent(event_handle)
            ov = _OVERLAPPED()
            ov.hEvent = event_handle
            ok = bool(_KERNEL32.ConnectNamedPipe(pipe_handle, ctypes.byref(ov)))
            if ok:
                self._connected = True
                return True

            err = ctypes.get_last_error()
            if err == _ERROR_PIPE_CONNECTED:
                self._connected = True
                return True
            if err != _ERROR_IO_PENDING:
                logger.debug("ConnectNamedPipe failed on %s: WinError %d", self._name, err)
                return False

            completed, _ = self._wait_overlapped(
                pipe_handle,
                event_handle,
                ov,
                stop_event,
                timeout_sec,
            )
            if completed:
                self._connected = True
                return True
            return False

    def write(self, data: bytes, stop_event: threading.Event, timeout_sec: float = 2.0) -> bool:
        """Write ``data`` completely to the pipe, aborting immediately on stop or close."""
        if not data:
            return not (self._closed or stop_event.is_set())

        with self._io_lock:
            with self._state_lock:
                if (
                    self._closed
                    or not self._connected
                    or self._pipe_handle is None
                    or self._event_handle is None
                ):
                    return False
                pipe_handle = self._pipe_handle
                event_handle = self._event_handle

            view = memoryview(data)
            offset = 0
            total = len(view)
            while offset < total:
                if self._closed or stop_event.is_set():
                    return False

                remaining_bytes = total - offset
                chunk_buf = (ctypes.c_ubyte * remaining_bytes).from_buffer_copy(view[offset:])
                _KERNEL32.ResetEvent(event_handle)
                ov = _OVERLAPPED()
                ov.hEvent = event_handle

                ok = bool(
                    _KERNEL32.WriteFile(
                        pipe_handle,
                        chunk_buf,
                        remaining_bytes,
                        None,
                        ctypes.byref(ov),
                    )
                )
                if ok:
                    transferred = wintypes.DWORD(0)
                    if not _KERNEL32.GetOverlappedResult(
                        pipe_handle,
                        ctypes.byref(ov),
                        ctypes.byref(transferred),
                        False,
                    ):
                        return False
                    written = int(transferred.value) or remaining_bytes
                    offset += written
                    continue

                err = ctypes.get_last_error()
                if err != _ERROR_IO_PENDING:
                    return False

                completed, written = self._wait_overlapped(
                    pipe_handle,
                    event_handle,
                    ov,
                    stop_event,
                    timeout_sec,
                )
                if not completed or written <= 0:
                    return False
                offset += written

            return True

    def cancel(self) -> None:
        """Abort any pending ``connect`` or ``write`` immediately without closing handles."""
        with self._state_lock:
            self._closed = True
            pipe_handle = self._pipe_handle
            if pipe_handle is not None:
                try:
                    _KERNEL32.CancelIoEx(pipe_handle, None)
                except Exception:
                    pass

    def close(self) -> None:
        """Cancel pending I/O and close Win32 pipe and event handles idempotently."""
        self.cancel()
        with self._io_lock:
            with self._state_lock:
                pipe_handle = self._pipe_handle
                event_handle = self._event_handle
                self._pipe_handle = None
                self._event_handle = None
                self._connected = False
        if pipe_handle is not None:
            try:
                _KERNEL32.CloseHandle(pipe_handle)
            except Exception:
                pass
        if event_handle is not None:
            try:
                _KERNEL32.CloseHandle(event_handle)
            except Exception:
                pass


class SystemAudioLoopbackCapture:
    """WASAPI loopback capture buffered into wall-clock paced 16-bit PCM chunks.

    Windows WASAPI loopback stops invoking callbacks whenever system audio is silent.
    ``pop_chunk()`` compensates by draining captured bytes when available and padding
    any deficit with zero-byte silence so FFmpeg always sees a continuous A/V-synced
    PCM stream.
    """

    def __init__(self, device: LoopbackDeviceInfo, chunk_ms: int = 20) -> None:
        self._device = device
        self._chunk_ms = max(10, int(chunk_ms))
        self._frame_bytes = max(2, device.channels * 2)
        self._frames_per_chunk = max(1, round(device.sample_rate * self._chunk_ms / 1000.0))
        self._chunk_bytes = self._frames_per_chunk * self._frame_bytes
        self._chunk_duration = self._frames_per_chunk / float(device.sample_rate)
        self._max_buffer_bytes = self._chunk_bytes * 15  # ~300ms ceiling

        self._buf_lock = threading.Lock()
        self._buffer = bytearray()

        self._pa: Any = None
        self._stream: Any = None
        self._stopped = False

    @property
    def chunk_bytes(self) -> int:
        """Byte size of a single fixed PCM chunk."""
        return self._chunk_bytes

    @property
    def chunk_duration(self) -> float:
        """Duration of a single PCM chunk in seconds."""
        return self._chunk_duration

    def _callback(
        self,
        in_data: bytes,
        _frame_count: int,
        _time_info: object,
        _status_flags: int,
    ) -> tuple[None, int]:
        import pyaudiowpatch as pyaudio

        if in_data and not self._stopped:
            with self._buf_lock:
                self._buffer.extend(in_data)
                if len(self._buffer) > self._max_buffer_bytes:
                    excess = len(self._buffer) - self._max_buffer_bytes
                    # Drop on whole PCM sample-frame boundary to preserve channel alignment.
                    aligned_drop = excess - (excess % self._frame_bytes)
                    if aligned_drop > 0:
                        del self._buffer[:aligned_drop]
        return (None, pyaudio.paContinue)

    def start(self) -> bool:
        """Open and start the WASAPI loopback callback stream, returning True on success."""
        if sys.platform != "win32":
            return False
        try:
            import pyaudiowpatch as pyaudio
        except Exception as exc:
            logger.warning("Cannot start WASAPI loopback capture (pyaudiowpatch missing): %s", exc)
            return False

        self._stopped = False
        try:
            pa = pyaudio.PyAudio()
            stream = pa.open(
                format=pyaudio.paInt16,
                channels=self._device.channels,
                rate=self._device.sample_rate,
                frames_per_buffer=self._frames_per_chunk,
                input=True,
                input_device_index=self._device.index,
                stream_callback=self._callback,
            )
            stream.start_stream()
            self._pa = pa
            self._stream = stream
            return True
        except Exception as exc:
            logger.warning(
                "Failed starting WASAPI loopback stream for %r (continuing with silence): %s",
                self._device.name,
                exc,
            )
            self.stop()
            return False

    def trim_to_single_chunk(self) -> None:
        """Discard stale pre-connect audio backlog beyond a single chunk for A/V sync."""
        with self._buf_lock:
            if len(self._buffer) > self._chunk_bytes:
                excess = len(self._buffer) - self._chunk_bytes
                aligned = excess - (excess % self._frame_bytes)
                if aligned > 0:
                    del self._buffer[:aligned]

    def pop_chunk(self) -> bytes:
        """Return exactly ``chunk_bytes`` of PCM, padding any quiet gap with zero silence."""
        with self._buf_lock:
            avail = len(self._buffer)
            if avail >= self._chunk_bytes:
                out = bytes(self._buffer[: self._chunk_bytes])
                del self._buffer[: self._chunk_bytes]
                return out
            if avail > 0:
                out = bytes(self._buffer)
                self._buffer.clear()
                return out + b"\x00" * (self._chunk_bytes - avail)
        return b"\x00" * self._chunk_bytes

    def stop(self) -> None:
        """Stop and release the PortAudio loopback stream idempotently."""
        self._stopped = True
        stream = self._stream
        pa = self._pa
        self._stream = None
        self._pa = None
        if stream is not None:
            try:
                stream.stop_stream()
            except Exception:
                pass
            try:
                stream.close()
            except Exception:
                pass
        if pa is not None:
            try:
                pa.terminate()
            except Exception:
                pass
