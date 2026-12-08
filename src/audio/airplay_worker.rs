use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const AIRPLAY_SAMPLE_RATE: u32 = 44_100;
#[allow(dead_code)]
pub const AIRPLAY_CHANNELS: u16 = 2;
#[allow(dead_code)]
pub const AIRPLAY_FRAMES_PER_PACKET: usize = 352;

const PCM_QUEUE_CAPACITY: usize = 64;
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(300);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_STARTUP_LINES: usize = 64;
const PCM_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const PCM_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const RESPAWN_BACKOFFS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(5),
];

const AIRPLAY_WORKER_PY: &str = r#"import asyncio
import binascii
import inspect
import json
import logging
from random import randrange
import struct
import sys
from time import monotonic
from typing import Any, Dict, List, Optional, Tuple
from uuid import uuid4

real_stdout = sys.stdout
sys.stdout = sys.stderr

logging.disable(logging.CRITICAL)

import srptools

# Newer srptools releases made `private` keyword-only while pyatv passes it positionally.
_orig_srp_init = srptools.SRPClientSession.__init__
_srp_private_param = inspect.signature(_orig_srp_init).parameters.get("private")
if (
    _srp_private_param is not None
    and _srp_private_param.kind == inspect.Parameter.KEYWORD_ONLY
):
    def _compat_srp_init(self, srp_context, private="", **kwargs):
        return _orig_srp_init(self, srp_context, private=private, **kwargs)

    srptools.SRPClientSession.__init__ = _compat_srp_init

from pyatv import exceptions
from pyatv.auth import hap_tlv8
from pyatv.auth.hap_channel import setup_channel
from pyatv.auth.hap_pairing import NO_CREDENTIALS, PairVerifyProcedure
from pyatv.auth.hap_session import HAPSession
from pyatv.auth.hap_srp import SRPAuthHandler, hkdf_expand
from pyatv.protocols.airplay.auth import (
    CONTROL_INPUT_INFO,
    CONTROL_OUTPUT_INFO,
    CONTROL_SALT,
)
from pyatv.protocols.airplay.channels import EventChannel
from pyatv.protocols.raop import timing
from pyatv.protocols.raop.fifo import PacketFifo
from pyatv.protocols.raop.packets import (
    AudioPacketHeader,
    RetransmitReqeust,
    SyncPacket,
    TimingPacket,
)
from pyatv.protocols.raop.protocols import StreamContext, TimingServer
from pyatv.protocols.raop.protocols.airplayv1 import AirPlayV1
from pyatv.protocols.raop.protocols.airplayv2 import (
    EVENTS_READ_INFO,
    EVENTS_SALT,
    EVENTS_WRITE_INFO,
    FEEDBACK_INTERVAL,
    AirPlayV2,
)
from pyatv.protocols.raop.stream_client import AudioProtocol
from pyatv.support.chacha20 import Chacha20Cipher8byteNonce
from pyatv.support.http import HttpConnection, decode_bplist_from_body, http_connect
from pyatv.support.rtsp import FRAMES_PER_PACKET, RtspSession

SAMPLE_RATE = 44100
CHANNELS = 2
BYTES_PER_CHANNEL = 2
FRAME_SIZE = CHANNELS * BYTES_PER_CHANNEL
PACKET_SIZE = FRAMES_PER_PACKET * FRAME_SIZE
MASTER_LATENCY_FRAMES = 88200
MAX_PCM_BUFFER_BYTES = SAMPLE_RATE * FRAME_SIZE * 2
PACKET_BACKLOG_SIZE = 1000
RECONNECT_BACKOFFS = (2.0, 4.0, 8.0, 15.0)

TRANSIENT_PIN = 3939
_AIRPLAY_HEADERS = {
    "User-Agent": "AirPlay/320.20",
    "Connection": "keep-alive",
    "X-Apple-HKP": 4,
    "Content-Type": "application/octet-stream",
}

SUPPORTS_UNIFIED_MEDIA_CONTROL = 1 << 38
SUPPORTS_SYSTEM_PAIRING = 1 << 43
SUPPORTS_COREUTILS_PAIRING = 1 << 48

HOME_ACCESS_ERROR_MSG = (
    "Home access restricted — in Apple Home app set Speakers & TV "
    "to 'Anyone on the Same Network'"
)


def emit(obj: Dict[str, Any]) -> None:
    try:
        real_stdout.write(json.dumps(obj) + "\n")
        real_stdout.flush()
    except BrokenPipeError:
        pass


def scalar_to_airplay_db(scalar: Any) -> float:
    try:
        val = float(scalar)
    except (TypeError, ValueError):
        return -144.0
    if val != val or val == float("inf") or val == float("-inf") or val <= 0.001:
        return -144.0
    clamped = max(0.0, min(1.0, val))
    return -30.0 + clamped * 30.0


def parse_info_features(raw: Any) -> int:
    if isinstance(raw, int):
        return raw
    if not isinstance(raw, str):
        return 0
    text = raw.strip()
    if not text:
        return 0
    try:
        if "," in text:
            low_s, high_s = text.split(",", 1)
            return (int(high_s.strip(), 0) << 32) | (int(low_s.strip(), 0) & 0xFFFFFFFF)
        return int(text, 0)
    except ValueError:
        return 0


def is_home_access_restricted_info(info: Dict[str, Any]) -> bool:
    acl = info.get("accessControlLevel")
    if acl is None:
        acl = info.get("acl")
    if acl is not None:
        try:
            if int(acl) == 1:
                return True
        except (TypeError, ValueError):
            if str(acl).strip() == "1":
                return True
    return False


def supports_airplay_v2(info: Dict[str, Any]) -> bool:
    features = parse_info_features(info.get("features"))
    if features & (
        SUPPORTS_UNIFIED_MEDIA_CONTROL
        | SUPPORTS_COREUTILS_PAIRING
        | SUPPORTS_SYSTEM_PAIRING
    ):
        return True
    model = str(info.get("model", "") or "")
    if model.startswith("AudioAccessory") or model.startswith("AppleTV"):
        return True
    return False


class HomeAccessRestrictedError(Exception):
    pass


class SafeTimingServer(TimingServer):
    def datagram_received(self, data: bytes, addr: Tuple[str, int]) -> None:
        if not self.transport or self.transport.is_closing():
            return
        try:
            req = TimingPacket.decode(data)
            recvtime_sec, recvtime_frac = timing.ntp2parts(timing.ntp_now())
            resp = TimingPacket.encode(
                req.proto,
                0x53 | 0x80,
                7,
                0,
                req.sendtime_sec,
                req.sendtime_frac,
                recvtime_sec,
                recvtime_frac,
                recvtime_sec,
                recvtime_frac,
            )
            self.transport.sendto(resp, addr)
        except Exception:
            pass

    @staticmethod
    def error_received(exc: Exception) -> None:
        pass


class SafePacketFifo(PacketFifo):
    def __setitem__(self, index: int, value: bytes) -> None:
        if index in self._items:
            del self._items[index]
        super().__setitem__(index, value)


class MasterClock:
    def __init__(self) -> None:
        self.sample_rate: int = SAMPLE_RATE
        self.channels: int = CHANNELS
        self.bytes_per_channel: int = BYTES_PER_CHANNEL
        self.latency: int = MASTER_LATENCY_FRAMES
        self.ssrc: int = randrange(1, 2**32)
        self.rtpseq: int = 0
        self.start_ts: int = 0
        self.head_ts: int = 0
        self.reset()

    def reset(self, next_seq: Optional[int] = None) -> None:
        if next_seq is None:
            self.rtpseq = randrange(2**16)
        else:
            self.rtpseq = next_seq & 0xFFFF
        self.start_ts = timing.ntp2ts(timing.ntp_now(), self.sample_rate)
        self.head_ts = self.start_ts

    @property
    def rtptime(self) -> int:
        return (self.head_ts - (self.start_ts - self.latency)) & 0xFFFFFFFF

    @property
    def rtptime_without_latency(self) -> int:
        return (self.head_ts - self.start_ts) & 0xFFFFFFFF

    def advance(self, frames: int) -> None:
        self.rtpseq = (self.rtpseq + 1) & 0xFFFF
        self.head_ts += frames


class ResilientHapTransientVerifier(PairVerifyProcedure):
    def __init__(self, http: HttpConnection, auth_handler: SRPAuthHandler) -> None:
        self.http = http
        self.srp = auth_handler

    async def verify_credentials(self) -> bool:
        self.srp.initialize()

        try:
            await self.http.post(
                "/pair-pin-start",
                headers=_AIRPLAY_HEADERS,
                allow_error=True,
            )
        except (exceptions.AuthenticationError, exceptions.HttpError):
            pass

        m1 = {
            hap_tlv8.TlvValue.Method: b"\x00",
            hap_tlv8.TlvValue.SeqNo: b"\x01",
            hap_tlv8.TlvValue.Flags: int.to_bytes(
                hap_tlv8.Flags.TransientPairing.value, 1, byteorder="big"
            ),
        }
        try:
            resp = await self.http.post(
                "/pair-setup",
                body=hap_tlv8.write_tlv(m1),
                headers=_AIRPLAY_HEADERS,
            )
        except exceptions.AuthenticationError as exc:
            raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG) from exc

        if not isinstance(resp.body, bytes):
            raise exceptions.InvalidResponseError(
                f"unexpected /pair-setup M2 response: {type(resp.body).__name__}"
            )

        pairing_data = hap_tlv8.read_tlv(resp.body)
        if hap_tlv8.TlvValue.Error in pairing_data:
            err_code = int.from_bytes(
                pairing_data[hap_tlv8.TlvValue.Error], byteorder="little"
            )
            if err_code in (
                hap_tlv8.ErrorCode.Authentication,
                hap_tlv8.ErrorCode.Unavailable,
                hap_tlv8.ErrorCode.Busy,
            ):
                raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG)
            raise exceptions.AuthenticationError(
                f"HAP transient pairing M2 failed (code={err_code})"
            )

        if (
            hap_tlv8.TlvValue.Salt not in pairing_data
            or hap_tlv8.TlvValue.PublicKey not in pairing_data
        ):
            raise exceptions.InvalidResponseError("missing Salt/PublicKey in M2")

        atv_salt = pairing_data[hap_tlv8.TlvValue.Salt]
        atv_pub_key = pairing_data[hap_tlv8.TlvValue.PublicKey]

        self.srp.step1(TRANSIENT_PIN)
        pub_key, proof = self.srp.step2(atv_pub_key, atv_salt)
        m3 = {
            hap_tlv8.TlvValue.SeqNo: b"\x03",
            hap_tlv8.TlvValue.PublicKey: pub_key,
            hap_tlv8.TlvValue.Proof: proof,
        }
        try:
            resp_m4 = await self.http.post(
                "/pair-setup",
                body=hap_tlv8.write_tlv(m3),
                headers=_AIRPLAY_HEADERS,
            )
        except exceptions.AuthenticationError as exc:
            raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG) from exc

        if isinstance(resp_m4.body, bytes) and resp_m4.body:
            m4_data = hap_tlv8.read_tlv(resp_m4.body)
            if hap_tlv8.TlvValue.Error in m4_data:
                err_code = int.from_bytes(
                    m4_data[hap_tlv8.TlvValue.Error], byteorder="little"
                )
                raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG)

        return True

    def encryption_keys(
        self, salt: str, output_info: str, input_info: str
    ) -> Tuple[bytes, bytes]:
        shared = binascii.unhexlify(self.srp.shared_key)
        output_key = hkdf_expand(salt, output_info, shared)
        input_key = hkdf_expand(salt, input_info, shared)
        return output_key, input_key


async def verify_connection_resilient(
    connection: HttpConnection,
) -> ResilientHapTransientVerifier:
    srp = SRPAuthHandler()
    srp.initialize()
    verifier = ResilientHapTransientVerifier(connection, srp)
    has_keys = await verifier.verify_credentials()
    if has_keys:
        output_key, input_key = verifier.encryption_keys(
            CONTROL_SALT, CONTROL_OUTPUT_INFO, CONTROL_INPUT_INFO
        )
        session = HAPSession()
        session.enable(output_key, input_key)
        connection.receive_processor = session.decrypt
        connection.send_processor = session.encrypt
    return verifier


class SharedClockControlClient(asyncio.DatagramProtocol):
    def __init__(self, master_clock: MasterClock, packet_backlog: SafePacketFifo) -> None:
        self.transport: Optional[asyncio.DatagramTransport] = None
        self.master_clock = master_clock
        self.packet_backlog = packet_backlog
        self.task: Optional[asyncio.Task] = None
        self.dest: Optional[Tuple[str, int]] = None
        self._resync_event = asyncio.Event()
        self._first_packet = True

    @property
    def port(self) -> int:
        if self.transport is None:
            return 0
        return self.transport.get_extra_info("socket").getsockname()[1]

    def connection_made(self, transport: asyncio.BaseTransport) -> None:
        self.transport = transport  # type: ignore[assignment]

    def start(self, addr: str, control_port: int) -> None:
        self.dest = (addr, control_port)
        self._first_packet = True
        self._resync_event.set()
        if self.task is None or self.task.done():
            self.task = asyncio.create_task(self._sync_loop())

    def trigger_resync(self) -> None:
        self._first_packet = True
        self._resync_event.set()

    def _send_sync_now(self) -> None:
        if self.transport is None or self.transport.is_closing() or self.dest is None:
            return
        current_time = timing.ts2ntp(
            self.master_clock.head_ts, self.master_clock.sample_rate
        )
        current_sec, current_frac = timing.ntp2parts(current_time)
        packet = SyncPacket.encode(
            0x90 if self._first_packet else 0x80,
            0xD4,
            0x0007,
            self.master_clock.rtptime_without_latency,
            current_sec,
            current_frac,
            self.master_clock.rtptime,
        )
        self._first_packet = False
        self.transport.sendto(packet, self.dest)

    async def _sync_loop(self) -> None:
        try:
            while self.transport is not None and not self.transport.is_closing():
                self._resync_event.clear()
                self._send_sync_now()
                try:
                    await asyncio.wait_for(self._resync_event.wait(), timeout=1.0)
                except asyncio.TimeoutError:
                    pass
        except asyncio.CancelledError:
            pass
        except Exception:
            pass

    def stop(self) -> None:
        if self.task is not None:
            self.task.cancel()
            self.task = None

    def close(self) -> None:
        self.stop()
        if self.transport is not None:
            self.transport.close()
            self.transport = None

    def datagram_received(self, data: bytes, addr: Tuple[str, int]) -> None:
        if len(data) < 8:
            return
        actual_type = data[1] & 0x7F
        if actual_type == 0x55:
            try:
                req = RetransmitReqeust.decode(data)
                for i in range(req.lost_packets):
                    seq = (req.lost_seqno + i) & 0xFFFF
                    if seq in self.packet_backlog:
                        packet = self.packet_backlog[seq]
                        resp = b"\x80\xd6" + packet[2:4] + packet
                        if self.transport and not self.transport.is_closing():
                            self.transport.sendto(resp, addr)
            except Exception:
                pass

    @staticmethod
    def error_received(exc: Exception) -> None:
        pass

    def connection_lost(self, exc: Optional[Exception]) -> None:
        self.stop()


class MultiRoomAirPlayV2(AirPlayV2):
    def __init__(
        self,
        context: StreamContext,
        rtsp: RtspSession,
        rtsp_lock: asyncio.Lock,
        on_disconnect,
    ) -> None:
        super().__init__(context, rtsp)
        self.rtsp_lock = rtsp_lock
        self._on_disconnect = on_disconnect

    async def _setup_base(self, timing_server_port: int) -> None:
        self._verifier = await verify_connection_resilient(self.rtsp.connection)

        setup_resp = await self.rtsp.setup(
            body={
                "deviceID": "AA:BB:CC:DD:EE:FF",
                "sessionUUID": str(uuid4()).upper(),
                "timingPort": timing_server_port,
                "timingProtocol": "NTP",
                "isMultiSelectAirPlay": True,
                "groupContainsGroupLeader": False,
                "macAddress": "AA:BB:CC:DD:EE:FF",
                "model": "iPhone14,3",
                "name": "Muzak",
                "osBuildVersion": "20F66",
                "osName": "iPhone OS",
                "osVersion": "16.5",
                "senderSupportsRelay": False,
                "sourceVersion": "690.7.1",
                "statsCollectionEnabled": False,
            }
        )
        resp = decode_bplist_from_body(setup_resp)
        event_port = int(resp.get("eventPort", 0) or 0)
        if event_port > 0:
            retries = 5
            transport = None
            while transport is None:
                try:
                    transport, _ = await setup_channel(
                        EventChannel,
                        self._verifier,
                        self.rtsp.connection.remote_ip,
                        event_port,
                        EVENTS_SALT,
                        EVENTS_READ_INFO,
                        EVENTS_WRITE_INFO,
                    )
                except ConnectionRefusedError:
                    retries -= 1
                    if retries == 0:
                        raise
                    await asyncio.sleep(0.5)
            self.event_channel = transport

    async def _feedback_task_loop(self) -> None:
        consecutive_failures = 0
        try:
            while True:
                await asyncio.sleep(FEEDBACK_INTERVAL)
                try:
                    async with self.rtsp_lock:
                        await self.rtsp.feedback()
                    consecutive_failures = 0
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    consecutive_failures += 1
                    if consecutive_failures >= 2 or self.rtsp.connection.transport is None:
                        self._on_disconnect(f"feedback lost: {exc}")
                        return
        except asyncio.CancelledError:
            return


class SpeakerSession:
    def __init__(
        self,
        target: Dict[str, Any],
        master_clock: MasterClock,
        on_disconnect,
    ) -> None:
        self.id: str = str(target["id"])
        self.name: str = str(target.get("name", self.id))
        self.host: str = str(target["host"])
        self.port: int = int(target["port"])
        self.apply_volume: bool = bool(target.get("apply_volume", False))
        self.volume_db: Optional[float] = (
            float(
                target.get(
                    "volume_db",
                    scalar_to_airplay_db(target.get("volume", 1.0)),
                )
            )
            if self.apply_volume
            else None
        )
        self.master_clock = master_clock
        self._on_disconnect = on_disconnect
        self.rtsp_lock = asyncio.Lock()
        self.packet_backlog = SafePacketFifo(PACKET_BACKLOG_SIZE)
        self.conn: Optional[HttpConnection] = None
        self.rtsp: Optional[RtspSession] = None
        self.context: Optional[StreamContext] = None
        self.protocol: Optional[Any] = None
        self.control_client: Optional[SharedClockControlClient] = None
        self.audio_transport: Optional[asyncio.DatagramTransport] = None
        self.is_v2: bool = True
        self.is_connected: bool = False
        self._closed: bool = False

    def _notify_disconnect(self, reason: str) -> None:
        if not self._closed and self.is_connected:
            self.is_connected = False
            self._on_disconnect(self.id, reason)

    async def connect(self, shared_timing_port: int) -> None:
        loop = asyncio.get_running_loop()
        self.conn = await asyncio.wait_for(
            http_connect(self.host, self.port), timeout=8.0
        )
        self.rtsp = RtspSession(self.conn)
        self.rtsp.session_id = self.master_clock.ssrc

        self.context = StreamContext()
        self.context.credentials = NO_CREDENTIALS
        self.context.sample_rate = SAMPLE_RATE
        self.context.channels = CHANNELS
        self.context.bytes_per_channel = BYTES_PER_CHANNEL
        self.context.latency = MASTER_LATENCY_FRAMES

        try:
            async with self.rtsp_lock:
                info = await self.rtsp.info()
        except exceptions.AuthenticationError as exc:
            raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG) from exc

        if is_home_access_restricted_info(info):
            raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG)

        self.is_v2 = supports_airplay_v2(info)

        _, control_proto = await loop.create_datagram_endpoint(
            lambda: SharedClockControlClient(self.master_clock, self.packet_backlog),
            local_addr=(self.conn.local_ip, 0),
        )
        self.control_client = control_proto  # type: ignore[assignment]

        if self.is_v2:
            self.protocol = MultiRoomAirPlayV2(
                self.context,
                self.rtsp,
                self.rtsp_lock,
                self._notify_disconnect,
            )
        else:
            self.protocol = AirPlayV1(self.context, self.rtsp)

        try:
            async with self.rtsp_lock:
                await self.protocol.setup(shared_timing_port, self.control_client.port)
        except exceptions.AuthenticationError as exc:
            raise HomeAccessRestrictedError(HOME_ACCESS_ERROR_MSG) from exc

        audio_transport, _ = await loop.create_datagram_endpoint(
            AudioProtocol,
            remote_addr=(self.conn.remote_ip, self.context.server_port),
        )
        self.audio_transport = audio_transport  # type: ignore[assignment]

        await self.protocol.start_feedback()

        async with self.rtsp_lock:
            await self.rtsp.record()
            await self.rtsp.flush(
                headers={
                    "Range": "npt=0-",
                    "Session": self.context.rtsp_session,
                    "RTP-Info": (
                        f"seq={self.master_clock.rtpseq};"
                        f"rtptime={self.master_clock.rtptime}"
                    ),
                }
            )
            if self.apply_volume and self.volume_db is not None:
                await self.rtsp.set_parameter("volume", f"{self.volume_db:.6f}\r\n")

        self.control_client.start(self.conn.remote_ip, self.context.control_port)
        self.is_connected = True

    def send_audio_packet(self, rtpseq: int, rtp_header: bytes, pcm_bytes: bytes) -> None:
        if not self.is_connected or self.audio_transport is None:
            return
        if self.audio_transport.is_closing():
            raise ConnectionResetError("audio UDP transport closed")

        cipher = getattr(self.protocol, "_cipher", None)
        if cipher is not None:
            nonce = cipher.out_nonce
            aad = rtp_header[4:12]
            encrypted = cipher.encrypt(pcm_bytes, aad=aad)
            packet = rtp_header + encrypted + nonce[-8:]
        else:
            packet = rtp_header + pcm_bytes

        self.packet_backlog[rtpseq] = packet
        self.audio_transport.sendto(packet)

    async def flush(self, rtpseq: int, rtptime: int) -> None:
        self.packet_backlog.clear()
        if not self.is_connected or self.rtsp is None or self.context is None:
            return
        try:
            async with self.rtsp_lock:
                await asyncio.wait_for(
                    self.rtsp.flush(
                        headers={
                            "Range": "npt=0-",
                            "Session": self.context.rtsp_session,
                            "RTP-Info": f"seq={rtpseq};rtptime={rtptime}",
                        }
                    ),
                    timeout=1.5,
                )
            if self.control_client is not None:
                self.control_client.trigger_resync()
        except Exception as exc:
            self._notify_disconnect(f"flush failed: {exc}")

    async def set_volume_db(self, volume_db: float) -> None:
        self.apply_volume = True
        self.volume_db = volume_db
        if not self.is_connected or self.rtsp is None:
            return
        try:
            async with self.rtsp_lock:
                await asyncio.wait_for(
                    self.rtsp.set_parameter("volume", f"{volume_db:.6f}\r\n"),
                    timeout=1.5,
                )
        except Exception as exc:
            self._notify_disconnect(f"set_volume failed: {exc}")

    async def teardown(self) -> None:
        self._closed = True
        self.is_connected = False
        self.packet_backlog.clear()
        if self.control_client is not None:
            self.control_client.close()
            self.control_client = None
        if self.protocol is not None:
            try:
                self.protocol.teardown()
            except Exception:
                pass
        if self.rtsp is not None and self.context is not None and self.conn is not None:
            if self.conn.transport is not None:
                try:
                    async with self.rtsp_lock:
                        await asyncio.wait_for(
                            self.rtsp.teardown(self.context.rtsp_session),
                            timeout=0.2,
                        )
                except Exception:
                    pass
        if self.audio_transport is not None:
            try:
                self.audio_transport.close()
            except Exception:
                pass
            self.audio_transport = None
        if self.conn is not None:
            try:
                self.conn.close()
            except Exception:
                pass
            self.conn = None


class MultiRoomWorker:
    def __init__(self) -> None:
        self.master_clock = MasterClock()
        self.timing_server: Optional[SafeTimingServer] = None
        self.pcm_server: Optional[asyncio.AbstractServer] = None
        self.pcm_port: int = 0
        self.pcm_buf = bytearray()
        self.pcm_event = asyncio.Event()
        self.shutdown_event = asyncio.Event()

        self.desired_targets: Dict[str, Dict[str, Any]] = {}
        self.active_speakers: Dict[str, SpeakerSession] = {}
        self.speaker_tasks: Dict[str, asyncio.Task] = {}

        self.first_audio_packet = True
        self.pacing_start: Optional[float] = None
        self.pacing_frames: int = 0
        self.active_flush_epoch: int = 1
        self.flush_in_progress: bool = False
        self.needs_clock_reanchor: bool = False
        self._reanchor_seq: Optional[int] = None
        self._stall_needs_flush: bool = False
        self._pcm_client_writer: Optional[asyncio.StreamWriter] = None
        self._pcm_client_task: Optional[asyncio.Task] = None

    async def start(self) -> None:
        loop = asyncio.get_running_loop()
        _, timing_proto = await loop.create_datagram_endpoint(
            SafeTimingServer,
            local_addr=("0.0.0.0", 0),
        )
        self.timing_server = timing_proto  # type: ignore[assignment]

        self.pcm_server = await asyncio.start_server(
            self._handle_pcm_client,
            host="127.0.0.1",
            port=0,
        )
        sockets = self.pcm_server.sockets or []
        if not sockets:
            raise RuntimeError("failed to bind PCM TCP server")
        self.pcm_port = int(sockets[0].getsockname()[1])

        emit({"event": "ready", "pcm_port": self.pcm_port})

    async def _handle_pcm_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        current_task = asyncio.current_task()
        prev_writer = self._pcm_client_writer
        prev_task = self._pcm_client_task
        self._pcm_client_writer = writer
        self._pcm_client_task = current_task

        if prev_writer is not None and prev_writer is not writer:
            try:
                prev_writer.close()
            except Exception:
                pass
        if prev_task is not None and prev_task is not current_task and not prev_task.done():
            prev_task.cancel()

        try:
            while not self.shutdown_event.is_set():
                hdr = await reader.readexactly(12)
                chunk_epoch, byte_len = struct.unpack(">QI", hdr)
                if byte_len == 0:
                    continue
                if byte_len > MAX_PCM_BUFFER_BYTES * 2:
                    break
                data = await reader.readexactly(byte_len)
                if not self.desired_targets:
                    continue
                if chunk_epoch < self.active_flush_epoch:
                    continue
                aligned_len = (len(data) // FRAME_SIZE) * FRAME_SIZE
                if aligned_len == 0:
                    continue
                self.pcm_buf.extend(data[:aligned_len])
                overflow = len(self.pcm_buf) - MAX_PCM_BUFFER_BYTES
                if overflow > 0:
                    drop = ((overflow + FRAME_SIZE - 1) // FRAME_SIZE) * FRAME_SIZE
                    del self.pcm_buf[:drop]
                if len(self.pcm_buf) >= PACKET_SIZE and not self.flush_in_progress:
                    self.pcm_event.set()
        except (asyncio.CancelledError, asyncio.IncompleteReadError, ConnectionError):
            pass
        except Exception:
            pass
        finally:
            if self._pcm_client_writer is writer:
                self._pcm_client_writer = None
            if self._pcm_client_task is current_task:
                self._pcm_client_task = None
            try:
                writer.close()
            except Exception:
                pass

    def _on_speaker_disconnected(self, speaker_id: str, reason: str) -> None:
        session = self.active_speakers.pop(speaker_id, None)
        if session is not None:
            asyncio.create_task(session.teardown())
        if speaker_id in self.desired_targets:
            emit(
                {
                    "event": "speaker_state",
                    "id": speaker_id,
                    "connected": False,
                    "error": reason,
                }
            )
            self._ensure_speaker_task(speaker_id)

    def _ensure_speaker_task(self, speaker_id: str) -> None:
        existing = self.speaker_tasks.get(speaker_id)
        if existing is not None and not existing.done():
            return
        self.speaker_tasks[speaker_id] = asyncio.create_task(
            self._speaker_connect_loop(speaker_id)
        )

    async def _speaker_connect_loop(self, speaker_id: str) -> None:
        attempt = 0
        while not self.shutdown_event.is_set():
            target = self.desired_targets.get(speaker_id)
            if target is None:
                return
            if speaker_id in self.active_speakers and self.active_speakers[speaker_id].is_connected:
                return

            if target.get("requires_home_access"):
                emit(
                    {
                        "event": "speaker_state",
                        "id": speaker_id,
                        "connected": False,
                        "error": HOME_ACCESS_ERROR_MSG,
                    }
                )
                return

            session = SpeakerSession(
                target,
                self.master_clock,
                self._on_speaker_disconnected,
            )
            try:
                timing_port = self.timing_server.port if self.timing_server else 0
                await session.connect(timing_port)
                if speaker_id not in self.desired_targets or self.shutdown_event.is_set():
                    await session.teardown()
                    return
                # Apply latest target volume if explicitly set during connect (re-check in case slider moved during await).
                for _ in range(4):
                    latest_target = self.desired_targets.get(speaker_id)
                    if latest_target is None or self.shutdown_event.is_set():
                        await session.teardown()
                        return
                    if not bool(latest_target.get("apply_volume", False)):
                        break
                    latest_db = float(
                        latest_target.get(
                            "volume_db",
                            scalar_to_airplay_db(latest_target.get("volume", 1.0)),
                        )
                    )
                    if session.volume_db is not None and abs(latest_db - session.volume_db) <= 0.01:
                        break
                    await session.set_volume_db(latest_db)
                if speaker_id not in self.desired_targets or self.shutdown_event.is_set():
                    await session.teardown()
                    return
                self.active_speakers[speaker_id] = session
                emit(
                    {
                        "event": "speaker_state",
                        "id": speaker_id,
                        "connected": True,
                        "error": None,
                    }
                )
                self.pcm_event.set()
                return
            except asyncio.CancelledError:
                await session.teardown()
                raise
            except HomeAccessRestrictedError as exc:
                await session.teardown()
                if speaker_id in self.desired_targets:
                    emit(
                        {
                            "event": "speaker_state",
                            "id": speaker_id,
                            "connected": False,
                            "error": str(exc),
                        }
                    )
                return
            except Exception as exc:
                await session.teardown()
                if speaker_id not in self.desired_targets or self.shutdown_event.is_set():
                    return
                emit(
                    {
                        "event": "speaker_state",
                        "id": speaker_id,
                        "connected": False,
                        "error": str(exc) or type(exc).__name__,
                    }
                )
                delay = RECONNECT_BACKOFFS[min(attempt, len(RECONNECT_BACKOFFS) - 1)]
                attempt += 1
                try:
                    await asyncio.wait_for(self.shutdown_event.wait(), timeout=delay)
                    return
                except asyncio.TimeoutError:
                    pass

    async def handle_set_targets(self, targets: List[Dict[str, Any]]) -> None:
        new_map: Dict[str, Dict[str, Any]] = {}
        for item in targets:
            if not isinstance(item, dict):
                continue
            sid = str(item.get("id", "")).strip()
            host = str(item.get("host", "")).strip()
            port = int(item.get("port", 0) or 0)
            if not sid or not host or port <= 0:
                continue
            new_map[sid] = item

        removed_ids = [sid for sid in list(self.desired_targets.keys()) if sid not in new_map]
        for sid in removed_ids:
            self.desired_targets.pop(sid, None)
            task = self.speaker_tasks.pop(sid, None)
            if task is not None and not task.done():
                task.cancel()
            session = self.active_speakers.pop(sid, None)
            if session is not None:
                asyncio.create_task(session.teardown())

        if not new_map:
            self.pcm_buf.clear()
            self.pacing_start = None
            self.pacing_frames = 0
            self.first_audio_packet = True
            self.needs_clock_reanchor = False
            self._reanchor_seq = None
            self._stall_needs_flush = False
            return

        if not self.active_speakers and not self.desired_targets:
            self.master_clock.reset()
            self.first_audio_packet = True
            self.pacing_start = None
            self.pacing_frames = 0
            self.needs_clock_reanchor = False
            self._reanchor_seq = None
            self._stall_needs_flush = False

        for sid, target in new_map.items():
            prev = self.desired_targets.get(sid)
            self.desired_targets[sid] = target
            existing = self.active_speakers.get(sid)
            endpoint_changed = (
                prev is not None
                and (
                    str(prev.get("host", "")) != str(target.get("host", ""))
                    or int(prev.get("port", 0) or 0) != int(target.get("port", 0) or 0)
                )
            )
            if endpoint_changed:
                task = self.speaker_tasks.pop(sid, None)
                if task is not None and not task.done():
                    task.cancel()
                if existing is not None:
                    self.active_speakers.pop(sid, None)
                    asyncio.create_task(existing.teardown())
                self._ensure_speaker_task(sid)
            elif existing is not None and existing.is_connected:
                if bool(target.get("apply_volume", False)):
                    new_db = float(
                        target.get(
                            "volume_db",
                            scalar_to_airplay_db(target.get("volume", 1.0)),
                        )
                    )
                    if existing.volume_db is None or abs(new_db - existing.volume_db) > 0.01:
                        asyncio.create_task(existing.set_volume_db(new_db))
            else:
                self._ensure_speaker_task(sid)

    async def handle_set_volume(self, cmd: Dict[str, Any]) -> None:
        sid = str(cmd.get("id", "")).strip()
        if not sid:
            return
        vol_db = float(
            cmd.get("volume_db", scalar_to_airplay_db(cmd.get("volume", 1.0)))
        )
        if sid in self.desired_targets:
            self.desired_targets[sid]["volume"] = cmd.get("volume", 1.0)
            self.desired_targets[sid]["volume_db"] = vol_db
            self.desired_targets[sid]["apply_volume"] = True
        session = self.active_speakers.get(sid)
        if session is not None and session.is_connected:
            asyncio.create_task(session.set_volume_db(vol_db))

    async def handle_flush_or_pause(self, cmd: Dict[str, Any]) -> None:
        cmd_epoch = cmd.get("flush_epoch")
        if cmd_epoch is not None:
            try:
                self.active_flush_epoch = max(self.active_flush_epoch, int(cmd_epoch))
            except (TypeError, ValueError):
                pass

        self.flush_in_progress = True
        try:
            flush_seq = self.master_clock.rtpseq
            flush_rtptime = self.master_clock.rtptime
            self.pcm_buf.clear()
            self.pacing_start = None
            self.pacing_frames = 0
            self.first_audio_packet = True
            self.needs_clock_reanchor = True
            self._reanchor_seq = (flush_seq + 1) & 0xFFFF
            self._stall_needs_flush = False

            connected = [s for s in self.active_speakers.values() if s.is_connected]
            if connected:
                await asyncio.gather(
                    *(s.flush(flush_seq, flush_rtptime) for s in connected),
                    return_exceptions=True,
                )
        finally:
            self.flush_in_progress = False
            if len(self.pcm_buf) >= PACKET_SIZE:
                self.pcm_event.set()

    async def handle_probe(self, req_id: Any, host: str, port: int) -> None:
        conn: Optional[HttpConnection] = None
        try:
            conn = await asyncio.wait_for(http_connect(host, port), timeout=5.0)
            rtsp = RtspSession(conn)
            info: Dict[str, Any] = {}
            requires_home_access = False
            hap_auth_status = "unauthenticated"

            try:
                info = await asyncio.wait_for(rtsp.info(), timeout=4.0)
            except exceptions.AuthenticationError:
                requires_home_access = True
                hap_auth_status = "home_access_restricted"

            name = info.get("name")
            model = info.get("model")
            initial_vol = info.get("initialVolume")
            status_flags = info.get("statusFlags")
            if is_home_access_restricted_info(info):
                requires_home_access = True
                hap_auth_status = "home_access_restricted"
            elif not requires_home_access and supports_airplay_v2(info):
                try:
                    srp = SRPAuthHandler()
                    srp.initialize()
                    verifier = ResilientHapTransientVerifier(conn, srp)
                    await asyncio.wait_for(verifier.verify_credentials(), timeout=4.0)
                    hap_auth_status = "ok"
                    requires_home_access = False
                except HomeAccessRestrictedError:
                    hap_auth_status = "home_access_restricted"
                    requires_home_access = True
                except exceptions.AuthenticationError:
                    hap_auth_status = "home_access_restricted"
                    requires_home_access = True
                except Exception as exc:
                    hap_auth_status = f"error: {exc}"

            result = {
                "host": host,
                "port": port,
                "name": str(name) if name is not None else None,
                "model": str(model) if model is not None else None,
                "initial_volume_db": float(initial_vol)
                if isinstance(initial_vol, (int, float))
                else None,
                "status_flags": int(status_flags)
                if isinstance(status_flags, int) and status_flags >= 0
                else None,
                "requires_home_access": bool(requires_home_access),
                "hap_auth_status": hap_auth_status,
            }
            emit({"event": "probe_result", "id": req_id, "ok": True, "result": result})
        except Exception as exc:
            emit(
                {
                    "event": "probe_result",
                    "id": req_id,
                    "ok": False,
                    "error": str(exc) or type(exc).__name__,
                }
            )
        finally:
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass

    async def handle_command(self, cmd: Dict[str, Any]) -> None:
        kind = str(cmd.get("cmd", "")).strip()
        if kind == "set_targets":
            await self.handle_set_targets(cmd.get("targets") or [])
        elif kind == "set_volume":
            await self.handle_set_volume(cmd)
        elif kind == "flush" or kind == "pause":
            await self.handle_flush_or_pause(cmd)
        elif kind == "probe":
            req_id = cmd.get("id")
            host = str(cmd.get("host", "")).strip()
            port = int(cmd.get("port", 0) or 0)
            if not host or port <= 0:
                emit(
                    {
                        "event": "probe_result",
                        "id": req_id,
                        "ok": False,
                        "error": "invalid probe host or port",
                    }
                )
            else:
                asyncio.create_task(self.handle_probe(req_id, host, port))
        elif kind == "shutdown":
            self.shutdown_event.set()
            self.pcm_event.set()

    async def pacing_loop(self) -> None:
        idle_since: Optional[float] = None
        while not self.shutdown_event.is_set():
            if self.flush_in_progress:
                self.pcm_event.clear()
                try:
                    await asyncio.wait_for(self.pcm_event.wait(), timeout=0.02)
                except asyncio.TimeoutError:
                    pass
                continue

            connected = [s for s in self.active_speakers.values() if s.is_connected]
            if not connected or len(self.pcm_buf) < PACKET_SIZE:
                if idle_since is None:
                    idle_since = monotonic()
                elif monotonic() - idle_since > 0.5:
                    self.pacing_start = None
                    self.pacing_frames = 0
                    if not self.needs_clock_reanchor:
                        now_ts = timing.ntp2ts(timing.ntp_now(), self.master_clock.sample_rate)
                        if now_ts - self.master_clock.head_ts > self.master_clock.sample_rate // 2:
                            self.needs_clock_reanchor = True
                            self._stall_needs_flush = True
                self.pcm_event.clear()
                try:
                    await asyncio.wait_for(self.pcm_event.wait(), timeout=0.05)
                except asyncio.TimeoutError:
                    pass
                continue

            idle_since = None
            if self.needs_clock_reanchor:
                if self._stall_needs_flush:
                    flush_seq = self.master_clock.rtpseq
                    flush_rtptime = self.master_clock.rtptime
                    self._reanchor_seq = (flush_seq + 1) & 0xFFFF
                    self._stall_needs_flush = False
                    self.flush_in_progress = True
                    try:
                        await asyncio.gather(
                            *(s.flush(flush_seq, flush_rtptime) for s in connected),
                            return_exceptions=True,
                        )
                    finally:
                        self.flush_in_progress = False
                    if self.shutdown_event.is_set() or self.flush_in_progress:
                        continue
                    connected = [s for s in self.active_speakers.values() if s.is_connected]
                    if not connected or len(self.pcm_buf) < PACKET_SIZE:
                        continue
                next_seq = (
                    self._reanchor_seq
                    if self._reanchor_seq is not None
                    else (self.master_clock.rtpseq + 1) & 0xFFFF
                )
                self._reanchor_seq = None
                self.master_clock.reset(next_seq=next_seq)
                self.needs_clock_reanchor = False
                self.first_audio_packet = True
                self.pacing_start = monotonic()
                self.pacing_frames = 0
                for session in connected:
                    if session.control_client is not None:
                        session.control_client.trigger_resync()
            elif self.pacing_start is None:
                self.pacing_start = monotonic()
                self.pacing_frames = 0
                if self.first_audio_packet:
                    next_seq = (
                        self._reanchor_seq
                        if self._reanchor_seq is not None
                        else (self.master_clock.rtpseq + 1) & 0xFFFF
                    )
                    self._reanchor_seq = None
                    self.master_clock.reset(next_seq=next_seq)
                    for session in connected:
                        if session.control_client is not None:
                            session.control_client.trigger_resync()

            pcm_bytes = bytes(self.pcm_buf[:PACKET_SIZE])
            del self.pcm_buf[:PACKET_SIZE]

            rtpseq = self.master_clock.rtpseq
            rtptime = self.master_clock.rtptime
            payload_type = 0xE0 if self.first_audio_packet else 0x60
            rtp_header = AudioPacketHeader.encode(
                0x80,
                payload_type,
                rtpseq,
                rtptime,
                self.master_clock.ssrc,
            )
            self.first_audio_packet = False

            failed: List[Tuple[str, str]] = []
            for session in list(connected):
                try:
                    session.send_audio_packet(rtpseq, rtp_header, pcm_bytes)
                except Exception as exc:
                    failed.append((session.id, str(exc) or type(exc).__name__))

            for sid, reason in failed:
                self._on_speaker_disconnected(sid, reason)

            self.master_clock.advance(FRAMES_PER_PACKET)
            self.pacing_frames += FRAMES_PER_PACKET

            target_mono = self.pacing_start + (self.pacing_frames / float(SAMPLE_RATE))
            sleep_s = target_mono - monotonic()
            if sleep_s > 0.0:
                await asyncio.sleep(sleep_s)
            elif sleep_s < -0.25:
                self.pacing_start = monotonic()
                self.pacing_frames = 0

    async def read_stdin_loop(self) -> None:
        loop = asyncio.get_running_loop()
        while not self.shutdown_event.is_set():
            raw_line = await loop.run_in_executor(None, sys.stdin.readline)
            if not raw_line:
                self.shutdown_event.set()
                self.pcm_event.set()
                break
            line = raw_line.strip()
            if not line:
                continue
            try:
                cmd = json.loads(line)
            except Exception:
                continue
            if isinstance(cmd, dict):
                await self.handle_command(cmd)

    async def teardown_all(self) -> None:
        for task in list(self.speaker_tasks.values()):
            if not task.done():
                task.cancel()
        self.speaker_tasks.clear()

        sessions = list(self.active_speakers.values())
        self.active_speakers.clear()
        if sessions:
            try:
                await asyncio.wait_for(
                    asyncio.gather(
                        *(s.teardown() for s in sessions),
                        return_exceptions=True,
                    ),
                    timeout=0.22,
                )
            except asyncio.TimeoutError:
                pass

        if self._pcm_client_task is not None and not self._pcm_client_task.done():
            self._pcm_client_task.cancel()
        self._pcm_client_task = None
        if self._pcm_client_writer is not None:
            try:
                self._pcm_client_writer.close()
            except Exception:
                pass
            self._pcm_client_writer = None

        if self.pcm_server is not None:
            self.pcm_server.close()
            self.pcm_server = None
        if self.timing_server is not None:
            self.timing_server.close()
            self.timing_server = None


async def main() -> None:
    worker = MultiRoomWorker()
    await worker.start()
    pacer = asyncio.create_task(worker.pacing_loop())
    try:
        await worker.read_stdin_loop()
    finally:
        worker.shutdown_event.set()
        worker.pcm_event.set()
        pacer.cancel()
        try:
            await pacer
        except asyncio.CancelledError:
            pass
        await worker.teardown_all()


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
"#;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirPlayTarget {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub volume: f32,
    #[serde(default)]
    pub has_explicit_volume: bool,
    pub model: Option<String>,
    pub requires_home_access: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirPlaySpeakerStatus {
    pub id: String,
    pub is_connected: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirPlayProbeResult {
    pub host: String,
    pub port: u16,
    pub name: Option<String>,
    pub model: Option<String>,
    pub initial_volume_db: Option<f64>,
    pub status_flags: Option<u64>,
    pub requires_home_access: bool,
    pub hap_auth_status: String,
}

pub fn volume_scalar_to_airplay_db(scalar: f32) -> f32 {
    if !scalar.is_finite() || scalar <= 0.001 {
        return -144.0;
    }
    let clamped = scalar.clamp(0.0, 1.0);
    -30.0 + clamped * 30.0
}

pub struct PcmToAirPlayConverter {
    src_sample_rate: u32,
    phase: f64,
    prev_frame: Option<(f32, f32)>,
}

impl Default for PcmToAirPlayConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl PcmToAirPlayConverter {
    pub fn new() -> Self {
        Self {
            src_sample_rate: 0,
            phase: 0.0,
            prev_frame: None,
        }
    }

    pub fn reset(&mut self) {
        self.src_sample_rate = 0;
        self.phase = 0.0;
        self.prev_frame = None;
    }

    pub fn convert(
        &mut self,
        input: &[f32],
        sample_rate: u32,
        channels: u16,
        gain: f32,
        out_bytes: &mut Vec<u8>,
    ) {
        if input.is_empty() || sample_rate == 0 || channels == 0 {
            return;
        }
        let ch = usize::from(channels);
        let input_frames = input.len() / ch;
        if input_frames == 0 {
            return;
        }

        let eff_gain = if gain.is_finite() && gain > 0.0 {
            gain
        } else {
            0.0
        };

        if self.src_sample_rate != sample_rate {
            self.src_sample_rate = sample_rate;
            self.phase = 0.0;
            self.prev_frame = None;
        }

        if sample_rate == AIRPLAY_SAMPLE_RATE {
            out_bytes.reserve(input_frames * 4);
            for frame_idx in 0..input_frames {
                let (l, r) = read_stereo_frame(input, frame_idx, ch);
                push_stereo_s16be(out_bytes, l * eff_gain, r * eff_gain);
            }
            self.prev_frame = Some(read_stereo_frame(input, input_frames - 1, ch));
            self.phase = 0.0;
            return;
        }

        let step = f64::from(sample_rate) / f64::from(AIRPLAY_SAMPLE_RATE);
        let estimated_out = ((input_frames as f64) / step).ceil() as usize + 2;
        out_bytes.reserve(estimated_out * 4);

        let limit = (input_frames - 1) as f64;
        while self.phase < limit {
            let (l, r) = if self.phase < 0.0 {
                let f0 = self
                    .prev_frame
                    .unwrap_or_else(|| read_stereo_frame(input, 0, ch));
                let f1 = read_stereo_frame(input, 0, ch);
                let frac = (self.phase + 1.0).clamp(0.0, 1.0) as f32;
                (
                    f0.0 + (f1.0 - f0.0) * frac,
                    f0.1 + (f1.1 - f0.1) * frac,
                )
            } else {
                let idx = self.phase.floor() as usize;
                if idx + 1 >= input_frames {
                    break;
                }
                let f0 = read_stereo_frame(input, idx, ch);
                let f1 = read_stereo_frame(input, idx + 1, ch);
                let frac = (self.phase - idx as f64) as f32;
                (
                    f0.0 + (f1.0 - f0.0) * frac,
                    f0.1 + (f1.1 - f0.1) * frac,
                )
            };

            push_stereo_s16be(out_bytes, l * eff_gain, r * eff_gain);
            self.phase += step;
        }

        self.prev_frame = Some(read_stereo_frame(input, input_frames - 1, ch));
        self.phase -= input_frames as f64;
    }
}

fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

fn read_stereo_frame(input: &[f32], frame_idx: usize, channels: usize) -> (f32, f32) {
    if channels == 1 {
        let s = sanitize_sample(input[frame_idx]);
        (s, s)
    } else {
        let base = frame_idx * channels;
        (
            sanitize_sample(input[base]),
            sanitize_sample(input[base + 1]),
        )
    }
}

fn push_stereo_s16be(out_bytes: &mut Vec<u8>, left: f32, right: f32) {
    let l = if left.is_finite() {
        left.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let r = if right.is_finite() {
        right.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let li = (l * 32767.0).round() as i16;
    let ri = (r * 32767.0).round() as i16;
    out_bytes.extend_from_slice(&li.to_be_bytes());
    out_bytes.extend_from_slice(&ri.to_be_bytes());
}

pub fn build_set_targets_cmd(targets: &[AirPlayTarget]) -> Value {
    let items: Vec<Value> = targets
        .iter()
        .map(|t| {
            let vol = if t.volume.is_finite() {
                t.volume.clamp(0.0, 1.0)
            } else {
                0.0
            };
            serde_json::json!({
                "id": t.id,
                "name": t.name,
                "host": t.host,
                "port": t.port,
                "volume": vol,
                "volume_db": volume_scalar_to_airplay_db(vol),
                "apply_volume": t.has_explicit_volume,
                "model": t.model,
                "requires_home_access": t.requires_home_access,
            })
        })
        .collect();
    serde_json::json!({
        "cmd": "set_targets",
        "targets": items,
    })
}

pub fn build_set_volume_cmd(id: &str, volume: f32) -> Value {
    let vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.0
    };
    serde_json::json!({
        "cmd": "set_volume",
        "id": id,
        "volume": vol,
        "volume_db": volume_scalar_to_airplay_db(vol),
    })
}

pub fn build_flush_cmd(flush_epoch: u64) -> Value {
    serde_json::json!({ "cmd": "flush", "flush_epoch": flush_epoch })
}

pub fn build_pause_cmd(flush_epoch: u64) -> Value {
    serde_json::json!({ "cmd": "pause", "flush_epoch": flush_epoch })
}

pub fn encode_pcm_frame_header(flush_epoch: u64, byte_len: u32) -> [u8; 12] {
    let mut hdr = [0u8; 12];
    hdr[..8].copy_from_slice(&flush_epoch.to_be_bytes());
    hdr[8..12].copy_from_slice(&byte_len.to_be_bytes());
    hdr
}

pub fn build_probe_cmd(req_id: u64, host: &str, port: u16) -> Value {
    serde_json::json!({
        "cmd": "probe",
        "id": req_id,
        "host": host,
        "port": port,
    })
}

fn build_shutdown_cmd() -> Value {
    serde_json::json!({ "cmd": "shutdown" })
}

pub fn resolve_uv_binary() -> Option<String> {
    let env_override = std::env::var("MUZAK_UV_BIN").ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    resolve_uv_binary_from(
        env_override.as_deref(),
        home.as_deref(),
        path_env.as_deref(),
    )
}

fn resolve_uv_binary_from(
    env_override: Option<&str>,
    home: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<String> {
    if let Some(custom) = env_override {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(home_dir) = home {
        let local_uv = home_dir.join(".local").join("bin").join("uv");
        if local_uv.is_file() {
            return Some(local_uv.to_string_lossy().into_owned());
        }
    }
    for candidate in ["/opt/homebrew/bin/uv", "/usr/local/bin/uv"] {
        if Path::new(candidate).is_file() {
            return Some(candidate.to_string());
        }
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join("uv");
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

struct PcmChunk {
    flush_epoch: u64,
    data: Vec<u8>,
}

struct BoundedPcmQueue {
    capacity: usize,
    chunks: VecDeque<PcmChunk>,
    dropped_chunks: u64,
}

impl BoundedPcmQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            chunks: VecDeque::with_capacity(capacity.max(1)),
            dropped_chunks: 0,
        }
    }

    fn push_drop_oldest(&mut self, flush_epoch: u64, data: Vec<u8>) -> bool {
        let mut did_drop = false;
        while self.chunks.len() >= self.capacity {
            self.chunks.pop_front();
            self.dropped_chunks = self.dropped_chunks.saturating_add(1);
            did_drop = true;
        }
        self.chunks.push_back(PcmChunk { flush_epoch, data });
        did_drop
    }

    fn pop_front(&mut self) -> Option<PcmChunk> {
        self.chunks.pop_front()
    }

    fn clear(&mut self) {
        self.chunks.clear();
    }

    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.chunks.len()
    }
}

struct PcmQueueState {
    queue: BoundedPcmQueue,
    pcm_port: Option<u16>,
    generation: u64,
}

struct ControlState {
    is_started: bool,
    is_ready: bool,
    targets: Vec<AirPlayTarget>,
    pending_commands: VecDeque<String>,
    active_stdin: Option<ChildStdin>,
    active_child: Option<Child>,
    fatal_error: Option<String>,
}

struct PendingProbe {
    result: Mutex<Option<Result<AirPlayProbeResult, String>>>,
    cv: Condvar,
}

impl PendingProbe {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<AirPlayProbeResult, String>) {
        let mut guard = lock_unpoison(&self.result);
        if guard.is_none() {
            *guard = Some(res);
        }
        self.cv.notify_all();
    }
}

type StatusCallback = Arc<dyn Fn(AirPlaySpeakerStatus) + Send + Sync>;

struct WorkerShared {
    is_shutdown: AtomicBool,
    has_active_targets: AtomicBool,
    master_volume_bits: AtomicU32,
    is_muted: AtomicBool,
    flush_epoch: AtomicU64,
    next_probe_id: AtomicU64,
    converter: Mutex<PcmToAirPlayConverter>,
    pcm: Mutex<PcmQueueState>,
    pcm_cv: Condvar,
    control: Mutex<ControlState>,
    control_cv: Condvar,
    statuses: Mutex<HashMap<String, AirPlaySpeakerStatus>>,
    status_callback: Mutex<Option<StatusCallback>>,
    pending_probes: Mutex<HashMap<u64, Arc<PendingProbe>>>,
}

impl WorkerShared {
    fn is_shutdown(&self) -> bool {
        self.is_shutdown.load(Ordering::Acquire)
    }

    fn effective_gain(&self) -> f32 {
        if self.is_muted.load(Ordering::Acquire) {
            return 0.0;
        }
        let vol = f32::from_bits(self.master_volume_bits.load(Ordering::Acquire));
        if vol.is_finite() {
            vol.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    fn send_or_queue_command(&self, payload: &Value) {
        let mut line = payload.to_string();
        line.push('\n');

        let mut ctrl = lock_unpoison(&self.control);
        if self.is_shutdown() {
            return;
        }
        if ctrl.is_ready
            && let Some(ref mut stdin) = ctrl.active_stdin
            && stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush())
                .is_ok()
        {
            return;
        }
        if ctrl.pending_commands.len() >= 128 {
            ctrl.pending_commands.pop_front();
        }
        ctrl.pending_commands.push_back(line);
        self.control_cv.notify_all();
    }

    fn clear_pcm_port(&self) {
        let mut pcm = lock_unpoison(&self.pcm);
        pcm.pcm_port = None;
        pcm.generation = pcm.generation.wrapping_add(1);
        self.pcm_cv.notify_all();
    }

    fn fail_all_pending_probes(&self, reason: &str) {
        let probes: Vec<Arc<PendingProbe>> = {
            let mut map = lock_unpoison(&self.pending_probes);
            map.drain().map(|(_, p)| p).collect()
        };
        for probe in probes {
            probe.complete(Err(reason.to_string()));
        }
    }

    fn emit_status_update(&self, status: AirPlaySpeakerStatus) {
        let is_desired = {
            let ctrl = lock_unpoison(&self.control);
            ctrl.targets.iter().any(|t| t.id == status.id)
        };
        let should_emit = {
            let mut map = lock_unpoison(&self.statuses);
            if !map.contains_key(&status.id) && !is_desired {
                return;
            }
            map.insert(status.id.clone(), status.clone());
            true
        };
        if should_emit {
            let cb = lock_unpoison(&self.status_callback).clone();
            if let Some(callback) = cb {
                callback(status);
            }
        }
    }

    fn terminate_active_child(&self) {
        let (stdin, child) = {
            let mut ctrl = lock_unpoison(&self.control);
            ctrl.is_ready = false;
            (ctrl.active_stdin.take(), ctrl.active_child.take())
        };
        self.clear_pcm_port();

        if let Some(mut stdin_pipe) = stdin {
            let mut line = build_shutdown_cmd().to_string();
            line.push('\n');
            let _ = stdin_pipe.write_all(line.as_bytes());
            let _ = stdin_pipe.flush();
            drop(stdin_pipe);
        }

        let Some(mut child) = child else {
            return;
        };

        let deadline = Instant::now() + SHUTDOWN_GRACE_PERIOD;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_child_process_group(&mut child);
                        return;
                    }
                    thread::sleep(SHUTDOWN_POLL_INTERVAL);
                }
                Err(_) => {
                    kill_child_process_group(&mut child);
                    return;
                }
            }
        }
    }
}

struct WorkerThreads {
    supervisor: Option<JoinHandle<()>>,
    pcm_writer: Option<JoinHandle<()>>,
}

pub struct AirPlayWorker {
    // Kept separate from thread JoinHandles so dropping AirPlayWorker runs Drop cleanly.
    shared: Arc<WorkerShared>,
    threads: Mutex<WorkerThreads>,
}

impl Default for AirPlayWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AirPlayWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl AirPlayWorker {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(WorkerShared {
                is_shutdown: AtomicBool::new(false),
                has_active_targets: AtomicBool::new(false),
                master_volume_bits: AtomicU32::new(1.0f32.to_bits()),
                is_muted: AtomicBool::new(false),
                flush_epoch: AtomicU64::new(1),
                next_probe_id: AtomicU64::new(1),
                converter: Mutex::new(PcmToAirPlayConverter::new()),
                pcm: Mutex::new(PcmQueueState {
                    queue: BoundedPcmQueue::new(PCM_QUEUE_CAPACITY),
                    pcm_port: None,
                    generation: 0,
                }),
                pcm_cv: Condvar::new(),
                control: Mutex::new(ControlState {
                    is_started: false,
                    is_ready: false,
                    targets: Vec::new(),
                    pending_commands: VecDeque::new(),
                    active_stdin: None,
                    active_child: None,
                    fatal_error: None,
                }),
                control_cv: Condvar::new(),
                statuses: Mutex::new(HashMap::new()),
                status_callback: Mutex::new(None),
                pending_probes: Mutex::new(HashMap::new()),
            }),
            threads: Mutex::new(WorkerThreads {
                supervisor: None,
                pcm_writer: None,
            }),
        }
    }

    pub fn set_status_callback(&self, cb: Arc<dyn Fn(AirPlaySpeakerStatus) + Send + Sync>) {
        let mut guard = lock_unpoison(&self.shared.status_callback);
        *guard = Some(cb);
    }

    pub fn set_targets(&self, targets: Vec<AirPlayTarget>) {
        if self.shared.is_shutdown() {
            return;
        }

        let normalized: Vec<AirPlayTarget> = targets
            .into_iter()
            .map(|mut t| {
                t.volume = if t.volume.is_finite() {
                    t.volume.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                t
            })
            .collect();

        let is_non_empty = !normalized.is_empty();
        self.shared
            .has_active_targets
            .store(is_non_empty, Ordering::Release);

        {
            let mut statuses = lock_unpoison(&self.shared.statuses);
            statuses.retain(|id, _| normalized.iter().any(|t| t.id == *id));
            for target in &normalized {
                statuses
                    .entry(target.id.clone())
                    .or_insert_with(|| AirPlaySpeakerStatus {
                        id: target.id.clone(),
                        is_connected: false,
                        error: None,
                    });
            }
        }

        if !is_non_empty {
            lock_unpoison(&self.shared.converter).reset();
            lock_unpoison(&self.shared.pcm).queue.clear();
        }

        let cmd = build_set_targets_cmd(&normalized);
        let should_send = {
            let mut ctrl = lock_unpoison(&self.shared.control);
            ctrl.targets = normalized;
            ctrl.is_started || is_non_empty
        };

        if !should_send {
            return;
        }

        if is_non_empty {
            self.ensure_started();
        }
        self.shared.send_or_queue_command(&cmd);
    }

    pub fn set_speaker_volume(&self, id: &str, volume: f32) {
        if self.shared.is_shutdown() {
            return;
        }
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let is_started = {
            let mut ctrl = lock_unpoison(&self.shared.control);
            for target in &mut ctrl.targets {
                if target.id == id {
                    target.volume = clamped;
                    target.has_explicit_volume = true;
                }
            }
            ctrl.is_started
        };
        if is_started {
            let cmd = build_set_volume_cmd(id, clamped);
            self.shared.send_or_queue_command(&cmd);
        }
    }

    pub fn set_master_volume_and_mute(&self, volume: f32, is_muted: bool) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shared
            .master_volume_bits
            .store(clamped.to_bits(), Ordering::Release);
        self.shared.is_muted.store(is_muted, Ordering::Release);
    }

    pub fn push_pcm_f32(&self, pcm: &[f32], sample_rate: u32, channels: u16) {
        if pcm.is_empty()
            || sample_rate == 0
            || channels == 0
            || self.shared.is_shutdown()
            || !self.shared.has_active_targets.load(Ordering::Acquire)
        {
            return;
        }

        let epoch = self.shared.flush_epoch.load(Ordering::Acquire);
        let gain = self.shared.effective_gain();
        let mut out_bytes = Vec::new();
        {
            let mut conv = lock_unpoison(&self.shared.converter);
            conv.convert(pcm, sample_rate, channels, gain, &mut out_bytes);
        }
        if out_bytes.is_empty() {
            return;
        }

        {
            let mut state = lock_unpoison(&self.shared.pcm);
            if self.shared.flush_epoch.load(Ordering::Acquire) != epoch {
                return;
            }
            state.queue.push_drop_oldest(epoch, out_bytes);
        }
        self.shared.pcm_cv.notify_one();
    }

    pub fn flush(&self) {
        let next_epoch = self.shared.flush_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        lock_unpoison(&self.shared.converter).reset();
        lock_unpoison(&self.shared.pcm).queue.clear();
        let is_started = lock_unpoison(&self.shared.control).is_started;
        if is_started && !self.shared.is_shutdown() {
            self.shared
                .send_or_queue_command(&build_flush_cmd(next_epoch));
        }
    }

    pub fn pause(&self) {
        let next_epoch = self.shared.flush_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        lock_unpoison(&self.shared.converter).reset();
        lock_unpoison(&self.shared.pcm).queue.clear();
        let is_started = lock_unpoison(&self.shared.control).is_started;
        if is_started && !self.shared.is_shutdown() {
            self.shared
                .send_or_queue_command(&build_pause_cmd(next_epoch));
        }
    }

    #[allow(dead_code)]
    pub fn flush_epoch(&self) -> u64 {
        self.shared.flush_epoch.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn speaker_statuses(&self) -> HashMap<String, AirPlaySpeakerStatus> {
        lock_unpoison(&self.shared.statuses).clone()
    }

    pub fn has_active_targets(&self) -> bool {
        self.shared.has_active_targets.load(Ordering::Acquire)
    }

    pub fn probe_speaker_silent(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<AirPlayProbeResult, String> {
        let trimmed_host = host.trim();
        if trimmed_host.is_empty() || port == 0 {
            return Err("invalid AirPlay probe host or port".to_string());
        }
        if self.shared.is_shutdown() {
            return Err("airplay worker is shut down".to_string());
        }

        self.ensure_started();

        if let Some(fatal) = lock_unpoison(&self.shared.control).fatal_error.clone() {
            return Err(fatal);
        }

        let req_id = self.shared.next_probe_id.fetch_add(1, Ordering::Relaxed);
        let pending = Arc::new(PendingProbe::new());
        {
            let mut probes = lock_unpoison(&self.shared.pending_probes);
            probes.insert(req_id, Arc::clone(&pending));
        }

        let cmd = build_probe_cmd(req_id, trimmed_host, port);
        self.shared.send_or_queue_command(&cmd);

        let deadline = Instant::now() + timeout;
        let mut slot = lock_unpoison(&pending.result);
        let outcome = loop {
            if let Some(res) = slot.take() {
                break res;
            }
            if self.shared.is_shutdown() {
                break Err("airplay worker shut down".to_string());
            }
            let now = Instant::now();
            if now >= deadline {
                break Err(format!(
                    "AirPlay silent probe timed out after {}ms for {trimmed_host}:{port}",
                    timeout.as_millis()
                ));
            }
            let remaining = (deadline - now).min(Duration::from_millis(50));
            let (next_slot, _) = pending
                .cv
                .wait_timeout(slot, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            slot = next_slot;
        };

        lock_unpoison(&self.shared.pending_probes).remove(&req_id);
        outcome
    }

    pub fn shutdown(&self) {
        self.shared.is_shutdown.store(true, Ordering::Release);
        self.shared
            .has_active_targets
            .store(false, Ordering::Release);

        {
            let mut pcm = lock_unpoison(&self.shared.pcm);
            pcm.queue.clear();
            pcm.pcm_port = None;
            pcm.generation = pcm.generation.wrapping_add(1);
        }
        self.shared.pcm_cv.notify_all();
        self.shared.control_cv.notify_all();
        self.shared
            .fail_all_pending_probes("airplay worker shut down");
        self.shared.terminate_active_child();

        let (supervisor, pcm_writer) = {
            let mut threads = lock_unpoison(&self.threads);
            (threads.supervisor.take(), threads.pcm_writer.take())
        };
        if let Some(handle) = pcm_writer {
            let _ = handle.join();
        }
        if let Some(handle) = supervisor {
            let _ = handle.join();
        }
    }

    fn ensure_started(&self) {
        if self.shared.is_shutdown() {
            return;
        }
        {
            let ctrl = lock_unpoison(&self.shared.control);
            if ctrl.is_started {
                return;
            }
        }

        let mut threads_guard = lock_unpoison(&self.threads);
        {
            let mut ctrl = lock_unpoison(&self.shared.control);
            if ctrl.is_started || self.shared.is_shutdown() {
                return;
            }
            ctrl.is_started = true;
            ctrl.fatal_error = None;
        }

        let shared_sup = Arc::clone(&self.shared);
        let sup_res = thread::Builder::new()
            .name("airplay-supervisor".to_string())
            .spawn(move || supervisor_loop(shared_sup));

        let shared_pcm = Arc::clone(&self.shared);
        let pcm_res = thread::Builder::new()
            .name("airplay-pcm-writer".to_string())
            .spawn(move || pcm_writer_loop(shared_pcm));

        match (sup_res, pcm_res) {
            (Ok(sup), Ok(pcm)) => {
                threads_guard.supervisor = Some(sup);
                threads_guard.pcm_writer = Some(pcm);
            }
            (sup_opt, pcm_opt) => {
                self.shared.is_shutdown.store(true, Ordering::Release);
                self.shared.control_cv.notify_all();
                self.shared.pcm_cv.notify_all();
                if let Ok(h) = sup_opt {
                    let _ = h.join();
                }
                if let Ok(h) = pcm_opt {
                    let _ = h.join();
                }
                let mut ctrl = lock_unpoison(&self.shared.control);
                ctrl.fatal_error = Some("failed to spawn AirPlay worker threads".to_string());
                ctrl.is_started = false;
            }
        }
    }
}

pub fn probe_airplay_speaker_silent(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<AirPlayProbeResult, String> {
    let worker = AirPlayWorker::new();
    let result = worker.probe_speaker_silent(host, port, timeout);
    worker.shutdown();
    result
}

enum SpawnOutcome {
    Ready {
        reader: BufReader<ChildStdout>,
        pcm_port: u16,
    },
    UvNotFound,
    Failed(String),
    Shutdown,
}

fn supervisor_loop(shared: Arc<WorkerShared>) {
    let mut respawn_attempt: usize = 0;

    while !shared.is_shutdown() {
        let should_run = {
            let ctrl = lock_unpoison(&shared.control);
            let has_probes = !lock_unpoison(&shared.pending_probes).is_empty();
            !ctrl.targets.is_empty() || !ctrl.pending_commands.is_empty() || has_probes
        };

        if !should_run {
            let mut ctrl = lock_unpoison(&shared.control);
            while !shared.is_shutdown()
                && ctrl.targets.is_empty()
                && ctrl.pending_commands.is_empty()
                && lock_unpoison(&shared.pending_probes).is_empty()
            {
                let (next, _) = shared
                    .control_cv
                    .wait_timeout(ctrl, Duration::from_millis(200))
                    .unwrap_or_else(PoisonError::into_inner);
                ctrl = next;
            }
            continue;
        }

        match spawn_python_worker(&shared) {
            SpawnOutcome::Shutdown => return,
            SpawnOutcome::UvNotFound => {
                let err = "uv binary not found (install uv or set MUZAK_UV_BIN)".to_string();
                {
                    let mut ctrl = lock_unpoison(&shared.control);
                    ctrl.fatal_error = Some(err.clone());
                }
                shared.fail_all_pending_probes(&err);
                mark_active_targets_error(&shared, &err);
                return;
            }
            SpawnOutcome::Failed(reason) => {
                shared.terminate_active_child();
                if shared.is_shutdown() {
                    return;
                }
                shared.fail_all_pending_probes(&reason);
                let has_remaining_work = prune_failed_pending_commands(&shared);
                mark_active_targets_error(&shared, &reason);
                if has_remaining_work {
                    wait_backoff_interruptible(&shared, respawn_attempt);
                    respawn_attempt = respawn_attempt.saturating_add(1);
                } else {
                    respawn_attempt = 0;
                }
                continue;
            }
            SpawnOutcome::Ready {
                mut reader,
                pcm_port,
            } => {
                respawn_attempt = 0;
                {
                    let mut pcm = lock_unpoison(&shared.pcm);
                    pcm.pcm_port = Some(pcm_port);
                    pcm.generation = pcm.generation.wrapping_add(1);
                }
                shared.pcm_cv.notify_all();

                flush_startup_commands(&shared);
                read_worker_events(&shared, &mut reader);

                shared.terminate_active_child();
                if shared.is_shutdown() {
                    return;
                }

                shared.fail_all_pending_probes("airplay worker exited unexpectedly");
                let has_remaining_work = prune_failed_pending_commands(&shared);
                if shared.has_active_targets.load(Ordering::Acquire) || has_remaining_work {
                    mark_active_targets_error(&shared, "AirPlay worker restarting");
                    wait_backoff_interruptible(&shared, respawn_attempt);
                    respawn_attempt = respawn_attempt.saturating_add(1);
                }
            }
        }
    }
}

fn spawn_python_worker(shared: &WorkerShared) -> SpawnOutcome {
    if shared.is_shutdown() {
        return SpawnOutcome::Shutdown;
    }

    let Some(uv_bin) = resolve_uv_binary() else {
        return SpawnOutcome::UvNotFound;
    };

    let mut cmd = Command::new(&uv_bin);
    cmd.args([
        "run",
        "--with",
        "pyatv",
        "python3",
        "-u",
        "-c",
        AIRPLAY_WORKER_PY,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return SpawnOutcome::UvNotFound,
        Err(err) => return SpawnOutcome::Failed(format!("failed to spawn uv AirPlay worker: {err}")),
    };

    let Some(stdin) = child.stdin.take() else {
        kill_child_process_group(&mut child);
        return SpawnOutcome::Failed("failed to attach AirPlay worker stdin".to_string());
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        kill_child_process_group(&mut child);
        return SpawnOutcome::Failed("failed to attach AirPlay worker stdout".to_string());
    };

    {
        let mut ctrl = lock_unpoison(&shared.control);
        if shared.is_shutdown() {
            drop(ctrl);
            drop(stdin);
            kill_child_process_group(&mut child);
            return SpawnOutcome::Shutdown;
        }
        ctrl.active_stdin = Some(stdin);
        ctrl.active_child = Some(child);
        ctrl.is_ready = false;
    }

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    for _ in 0..MAX_STARTUP_LINES {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                return if shared.is_shutdown() {
                    SpawnOutcome::Shutdown
                } else {
                    SpawnOutcome::Failed("AirPlay worker exited before ready".to_string())
                };
            }
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                    && val.get("event").and_then(Value::as_str) == Some("ready")
                    && let Some(port) = val.get("pcm_port").and_then(Value::as_u64)
                    && let Ok(pcm_port) = u16::try_from(port)
                    && pcm_port > 0
                {
                    return SpawnOutcome::Ready { reader, pcm_port };
                }
            }
            Err(err) => {
                return if shared.is_shutdown() {
                    SpawnOutcome::Shutdown
                } else {
                    SpawnOutcome::Failed(format!("error reading AirPlay worker startup: {err}"))
                };
            }
        }
    }

    SpawnOutcome::Failed("AirPlay worker did not emit ready handshake".to_string())
}

fn flush_startup_commands(shared: &WorkerShared) {
    let mut ctrl = lock_unpoison(&shared.control);
    if shared.is_shutdown() {
        return;
    }
    ctrl.is_ready = true;

    let mut queued: Vec<String> = ctrl.pending_commands.drain(..).collect();
    let has_set_targets = queued.iter().any(|line| line.contains("\"set_targets\""));
    if !has_set_targets && !ctrl.targets.is_empty() {
        let mut line = build_set_targets_cmd(&ctrl.targets).to_string();
        line.push('\n');
        queued.insert(0, line);
    }

    if let Some(ref mut stdin) = ctrl.active_stdin {
        for line in queued {
            if stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush())
                .is_err()
            {
                ctrl.is_ready = false;
                break;
            }
        }
    }
}

fn read_worker_events(shared: &WorkerShared, reader: &mut BufReader<ChildStdout>) {
    let mut line = String::new();
    while !shared.is_shutdown() {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_worker_event(shared, &val);
            }
        }
    }
}

fn handle_worker_event(shared: &WorkerShared, val: &Value) {
    let Some(event) = val.get("event").and_then(Value::as_str) else {
        return;
    };
    match event {
        "speaker_state" => {
            let Some(id) = val.get("id").and_then(Value::as_str) else {
                return;
            };
            let is_connected = val
                .get("connected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let error = val
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            shared.emit_status_update(AirPlaySpeakerStatus {
                id: id.to_string(),
                is_connected,
                error,
            });
        }
        "probe_result" => {
            let Some(req_id) = val.get("id").and_then(Value::as_u64) else {
                return;
            };
            let pending = lock_unpoison(&shared.pending_probes).remove(&req_id);
            let Some(pending) = pending else {
                return;
            };
            let res = if val.get("ok").and_then(Value::as_bool) == Some(true) {
                val.get("result")
                    .cloned()
                    .ok_or_else(|| "probe response missing result payload".to_string())
                    .and_then(|v| {
                        serde_json::from_value::<AirPlayProbeResult>(v)
                            .map_err(|e| format!("failed to parse probe result: {e}"))
                    })
            } else {
                let err_msg = val
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("AirPlay silent probe failed")
                    .to_string();
                Err(err_msg)
            };
            pending.complete(res);
        }
        _ => {}
    }
}

fn is_probe_command_line(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|v| v.get("cmd").and_then(Value::as_str).map(|c| c == "probe"))
        .unwrap_or(false)
}

fn prune_failed_pending_commands(shared: &WorkerShared) -> bool {
    let mut ctrl = lock_unpoison(&shared.control);
    ctrl.pending_commands
        .retain(|line| !is_probe_command_line(line));
    let has_probes = !lock_unpoison(&shared.pending_probes).is_empty();
    if ctrl.targets.is_empty() && !has_probes {
        ctrl.pending_commands.clear();
        false
    } else {
        !ctrl.targets.is_empty() || !ctrl.pending_commands.is_empty() || has_probes
    }
}

fn mark_active_targets_error(shared: &WorkerShared, err: &str) {
    let ids: Vec<String> = {
        let ctrl = lock_unpoison(&shared.control);
        ctrl.targets.iter().map(|t| t.id.clone()).collect()
    };
    for id in ids {
        shared.emit_status_update(AirPlaySpeakerStatus {
            id,
            is_connected: false,
            error: Some(err.to_string()),
        });
    }
}

fn wait_backoff_interruptible(shared: &WorkerShared, attempt: usize) {
    let delay = RESPAWN_BACKOFFS[attempt.min(RESPAWN_BACKOFFS.len() - 1)];
    let deadline = Instant::now() + delay;
    let mut ctrl = lock_unpoison(&shared.control);
    while !shared.is_shutdown() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        let (next, _) = shared
            .control_cv
            .wait_timeout(ctrl, step)
            .unwrap_or_else(PoisonError::into_inner);
        ctrl = next;
    }
}

fn pcm_writer_loop(shared: Arc<WorkerShared>) {
    let mut stream: Option<(u64, TcpStream)> = None;
    let mut frame_buf: Vec<u8> = Vec::new();

    loop {
        let (port, generation, chunk) = {
            let mut state = lock_unpoison(&shared.pcm);
            loop {
                if shared.is_shutdown() {
                    return;
                }
                if let Some(port) = state.pcm_port
                    && !state.queue.is_empty()
                {
                    let Some(chunk) = state.queue.pop_front() else {
                        continue;
                    };
                    break (port, state.generation, chunk);
                }
                if state.pcm_port.is_none() {
                    stream = None;
                }
                state = shared
                    .pcm_cv
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        if chunk.flush_epoch < shared.flush_epoch.load(Ordering::Acquire) {
            continue;
        }
        let Ok(byte_len) = u32::try_from(chunk.data.len()) else {
            continue;
        };

        let needs_reconnect = match stream {
            Some((gen_id, _)) => gen_id != generation,
            None => true,
        };
        if needs_reconnect {
            stream = None;
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            match TcpStream::connect_timeout(&addr, PCM_CONNECT_TIMEOUT) {
                Ok(tcp) => {
                    let _ = tcp.set_nodelay(true);
                    let _ = tcp.set_write_timeout(Some(PCM_WRITE_TIMEOUT));
                    stream = Some((generation, tcp));
                }
                Err(_) => {
                    if shared.is_shutdown() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
        }

        let header = encode_pcm_frame_header(chunk.flush_epoch, byte_len);
        frame_buf.clear();
        frame_buf.reserve(header.len() + chunk.data.len());
        frame_buf.extend_from_slice(&header);
        frame_buf.extend_from_slice(&chunk.data);

        if let Some((_, ref mut tcp)) = stream
            && tcp.write_all(&frame_buf).is_err()
        {
            stream = None;
            if shared.is_shutdown() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn kill_child_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if pid > 0 {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_s16be_samples(bytes: &[u8]) -> Vec<i16> {
        assert_eq!(bytes.len() % 2, 0);
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_be_bytes(*c))
            .collect()
    }

    #[test]
    fn volume_scalar_to_airplay_db_maps_bounds_and_edge_cases() {
        assert_eq!(volume_scalar_to_airplay_db(0.0), -144.0);
        assert_eq!(volume_scalar_to_airplay_db(0.001), -144.0);
        assert_eq!(volume_scalar_to_airplay_db(-0.5), -144.0);
        assert_eq!(volume_scalar_to_airplay_db(f32::NAN), -144.0);
        assert_eq!(volume_scalar_to_airplay_db(f32::INFINITY), -144.0);
        assert_eq!(volume_scalar_to_airplay_db(f32::NEG_INFINITY), -144.0);
        assert!((volume_scalar_to_airplay_db(0.5) - (-15.0)).abs() < 1e-5);
        assert!((volume_scalar_to_airplay_db(1.0) - 0.0).abs() < 1e-5);
        assert!((volume_scalar_to_airplay_db(2.5) - 0.0).abs() < 1e-5);
        assert!((volume_scalar_to_airplay_db(0.01) - (-29.7)).abs() < 1e-4);
    }

    #[test]
    fn converter_44100_stereo_passthrough_clipping_and_nan_sanitization() {
        let mut conv = PcmToAirPlayConverter::new();
        let input = [
            0.0f32,
            1.0,
            -1.0,
            0.5,
            2.5,
            -3.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.5,
        ];
        let mut out = Vec::new();
        conv.convert(&input, AIRPLAY_SAMPLE_RATE, 2, 1.0, &mut out);

        assert_eq!(out.len(), input.len() * 2);
        let samples = decode_s16be_samples(&out);
        assert_eq!(
            samples,
            vec![0, 32767, -32767, 16384, 32767, -32767, 0, 0, 0, -16384]
        );
    }

    #[test]
    fn converter_outputs_big_endian_s16be_wire_bytes_for_passthrough_and_resampled() {
        let mut passthrough_conv = PcmToAirPlayConverter::new();
        let passthrough_input = [1.0f32, -1.0, 1.0 / 32767.0, 0.0];
        let mut passthrough_out = Vec::new();
        passthrough_conv.convert(
            &passthrough_input,
            AIRPLAY_SAMPLE_RATE,
            2,
            1.0,
            &mut passthrough_out,
        );
        assert_eq!(
            passthrough_out,
            vec![0x7F, 0xFF, 0x80, 0x01, 0x00, 0x01, 0x00, 0x00]
        );
        assert_ne!(&passthrough_out[4..6], &[0x01, 0x00]);

        let mut resampled_conv = PcmToAirPlayConverter::new();
        let high_low_input = [1.0f32, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0];
        let mut high_low_out = Vec::new();
        resampled_conv.convert(&high_low_input, 48_000, 2, 1.0, &mut high_low_out);
        assert!(!high_low_out.is_empty());
        assert_eq!(high_low_out.len() % 4, 0);
        for frame in high_low_out.as_chunks::<4>().0 {
            assert_eq!(frame, &[0x7F, 0xFF, 0x80, 0x01]);
            assert_ne!(frame, &[0xFF, 0x7F, 0x01, 0x80]);
        }

        resampled_conv.reset();
        let lsb_input = [
            1.0f32 / 32767.0,
            0.0,
            1.0 / 32767.0,
            0.0,
            1.0 / 32767.0,
            0.0,
            1.0 / 32767.0,
            0.0,
        ];
        let mut lsb_out = Vec::new();
        resampled_conv.convert(&lsb_input, 48_000, 2, 1.0, &mut lsb_out);
        assert!(!lsb_out.is_empty());
        assert_eq!(lsb_out.len() % 4, 0);
        for frame in lsb_out.as_chunks::<4>().0 {
            assert_eq!(frame, &[0x00, 0x01, 0x00, 0x00]);
            assert_ne!(frame, &[0x01, 0x00, 0x00, 0x00]);
        }
    }

    #[test]
    fn converter_48k_stereo_resampling_ratio_and_chunk_phase_continuity() {
        let total_frames = 48_000usize;
        let freq = 440.0f64;
        let mut full_input = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let t = i as f64 / 48_000.0;
            let l = (2.0 * std::f64::consts::PI * freq * t).sin() as f32 * 0.75;
            let r = (2.0 * std::f64::consts::PI * freq * t).cos() as f32 * 0.75;
            full_input.push(l);
            full_input.push(r);
        }

        let mut single_conv = PcmToAirPlayConverter::new();
        let mut single_out = Vec::new();
        single_conv.convert(&full_input, 48_000, 2, 1.0, &mut single_out);

        let mut chunked_conv = PcmToAirPlayConverter::new();
        let mut chunked_out = Vec::new();
        for chunk in full_input.chunks(480 * 2) {
            chunked_conv.convert(chunk, 48_000, 2, 1.0, &mut chunked_out);
        }

        let single_frames = single_out.len() / 4;
        let chunked_frames = chunked_out.len() / 4;
        assert!(
            (single_frames as isize - 44_100).abs() <= 2,
            "expected ~44100 output frames, got {single_frames}"
        );
        assert_eq!(
            single_frames, chunked_frames,
            "chunked resampling must preserve exact output frame count"
        );

        let single_samples = decode_s16be_samples(&single_out);
        let chunked_samples = decode_s16be_samples(&chunked_out);
        let max_diff = single_samples
            .iter()
            .zip(chunked_samples.iter())
            .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
            .max()
            .unwrap_or(0);
        assert!(
            max_diff <= 1,
            "chunked resampling diverged from contiguous resampling (max sample diff={max_diff})"
        );
    }

    #[test]
    fn converter_mono_duplication_and_gain_scaling() {
        let mut conv = PcmToAirPlayConverter::new();
        let mono = [0.8f32, -0.4, 0.2, 0.0];

        let mut half_gain = Vec::new();
        conv.convert(&mono, AIRPLAY_SAMPLE_RATE, 1, 0.5, &mut half_gain);
        let samples = decode_s16be_samples(&half_gain);
        assert_eq!(samples.len(), mono.len() * 2);
        for (idx, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(pair[0], pair[1], "mono frame {idx} must duplicate L=R");
            let expected = (mono[idx] * 0.5 * 32767.0).round() as i16;
            assert_eq!(pair[0], expected);
        }

        let mut zero_gain = Vec::new();
        conv.reset();
        conv.convert(&mono, AIRPLAY_SAMPLE_RATE, 1, 0.0, &mut zero_gain);
        let muted = decode_s16be_samples(&zero_gain);
        assert!(muted.iter().all(|&s| s == 0));
    }

    #[test]
    fn command_json_builders_produce_expected_wire_format() {
        let default_vol_target = AirPlayTarget {
            id: "hp-1".to_string(),
            name: "Living Room".to_string(),
            host: "192.0.2.50".to_string(),
            port: 7000,
            volume: 0.5,
            has_explicit_volume: false,
            model: Some("AudioAccessory5,1".to_string()),
            requires_home_access: false,
        };
        let explicit_vol_target = AirPlayTarget {
            id: "hp-2".to_string(),
            name: "Office".to_string(),
            host: "192.0.2.51".to_string(),
            port: 7000,
            volume: 0.5,
            has_explicit_volume: true,
            model: Some("AudioAccessory5,1".to_string()),
            requires_home_access: false,
        };
        let set_targets = build_set_targets_cmd(&[default_vol_target, explicit_vol_target]);
        assert_eq!(set_targets["cmd"], "set_targets");
        assert_eq!(set_targets["targets"][0]["id"], "hp-1");
        assert_eq!(set_targets["targets"][0]["port"], 7000);
        assert_eq!(set_targets["targets"][0]["apply_volume"], false);
        assert!((set_targets["targets"][0]["volume_db"].as_f64().unwrap() - (-15.0)).abs() < 1e-4);
        assert_eq!(set_targets["targets"][1]["id"], "hp-2");
        assert_eq!(set_targets["targets"][1]["apply_volume"], true);

        let set_vol = build_set_volume_cmd("hp-1", 0.0);
        assert_eq!(set_vol["cmd"], "set_volume");
        assert_eq!(set_vol["id"], "hp-1");
        assert_eq!(set_vol["volume_db"], -144.0);

        let flush = build_flush_cmd(7);
        assert_eq!(flush["cmd"], "flush");
        assert_eq!(flush["flush_epoch"], 7);

        let pause = build_pause_cmd(8);
        assert_eq!(pause["cmd"], "pause");
        assert_eq!(pause["flush_epoch"], 8);

        let probe = build_probe_cmd(42, "127.0.0.1", 7000);
        assert_eq!(probe["cmd"], "probe");
        assert_eq!(probe["id"], 42);
        assert_eq!(probe["host"], "127.0.0.1");
        assert_eq!(probe["port"], 7000);
    }

    #[test]
    fn bounded_pcm_queue_drops_oldest_under_load_without_blocking() {
        let mut q = BoundedPcmQueue::new(PCM_QUEUE_CAPACITY);
        for i in 0u32..200 {
            let dropped = q.push_drop_oldest(1, i.to_le_bytes().to_vec());
            if (i as usize) < PCM_QUEUE_CAPACITY {
                assert!(!dropped);
            } else {
                assert!(dropped);
            }
        }
        assert_eq!(q.len(), PCM_QUEUE_CAPACITY);
        assert_eq!(q.dropped_chunks, (200 - PCM_QUEUE_CAPACITY) as u64);

        let first = q.pop_front().expect("first chunk present");
        assert_eq!(first.flush_epoch, 1);
        let first_id = u32::from_le_bytes([
            first.data[0],
            first.data[1],
            first.data[2],
            first.data[3],
        ]);
        assert_eq!(first_id, (200 - PCM_QUEUE_CAPACITY) as u32);
    }

    #[test]
    fn flush_epoch_header_framing_and_monotonic_increment_on_flush_and_pause() {
        let hdr = encode_pcm_frame_header(0x0102_0304_0506_0708, 1408);
        assert_eq!(hdr.len(), 12);
        assert_eq!(u64::from_be_bytes(hdr[..8].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(u32::from_be_bytes(hdr[8..12].try_into().unwrap()), 1408);

        let worker = AirPlayWorker::new();
        assert_eq!(worker.flush_epoch(), 1);
        worker.flush();
        assert_eq!(worker.flush_epoch(), 2);
        worker.pause();
        assert_eq!(worker.flush_epoch(), 3);
        worker.flush();
        assert_eq!(worker.flush_epoch(), 4);
    }

    #[test]
    fn prune_failed_pending_commands_drops_stale_probes_and_prevents_idle_respawn() {
        let worker = AirPlayWorker::new();
        {
            let mut ctrl = lock_unpoison(&worker.shared.control);
            ctrl.pending_commands
                .push_back(format!("{}\n", build_probe_cmd(1, "127.0.0.1", 7000)));
            ctrl.pending_commands
                .push_back(format!("{}\n", build_flush_cmd(2)));
        }
        let has_work = prune_failed_pending_commands(&worker.shared);
        assert!(!has_work);
        assert!(lock_unpoison(&worker.shared.control).pending_commands.is_empty());
    }

    #[test]
    fn worker_is_lazy_and_push_never_blocks_when_inactive() {
        let worker = AirPlayWorker::new();
        assert!(!worker.has_active_targets());
        assert!(!lock_unpoison(&worker.shared.control).is_started);

        let samples = vec![0.25f32; 4096];
        for _ in 0..128 {
            worker.push_pcm_f32(&samples, 48_000, 2);
        }
        assert!(!lock_unpoison(&worker.shared.control).is_started);
        assert!(lock_unpoison(&worker.shared.pcm).queue.is_empty());

        worker.set_targets(Vec::new());
        assert!(!lock_unpoison(&worker.shared.control).is_started);
    }

    #[test]
    fn set_speaker_volume_marks_target_explicit_volume_for_respawns() {
        let worker = AirPlayWorker::new();
        {
            let mut ctrl = lock_unpoison(&worker.shared.control);
            ctrl.targets.push(AirPlayTarget {
                id: "hp-1".to_string(),
                name: "Living Room".to_string(),
                host: "192.0.2.50".to_string(),
                port: 7000,
                volume: 1.0,
                has_explicit_volume: false,
                model: Some("AudioAccessory5,1".to_string()),
                requires_home_access: false,
            });
        }

        worker.set_speaker_volume("hp-1", 0.35);

        let ctrl = lock_unpoison(&worker.shared.control);
        assert_eq!(ctrl.targets.len(), 1);
        assert!(ctrl.targets[0].has_explicit_volume);
        assert!((ctrl.targets[0].volume - 0.35).abs() < 1e-6);
    }
}
