#!/usr/bin/env python3
"""Loopback-only dictation worker. No network resolution or audio files."""
import argparse
import asyncio
import gc
import io
import logging
import os
import re
import struct
import time
import wave
from email.message import Message
from pathlib import Path

os.environ['HF_HUB_OFFLINE'] = '1'
os.environ['HF_HUB_DISABLE_TELEMETRY'] = '1'
os.environ['OPENBLAS_NUM_THREADS'] = '1'

import numpy as np
import onnx_asr
import onnxruntime as ort
from aiohttp import web

MODEL = 'gigaam-v4-e2e-rnnt'
RATE = 16000
LIMIT = 8 * 1024 * 1024


def hub_dirs():
    candidates = []
    hf_hub_cache = os.environ.get('HF_HUB_CACHE')
    if hf_hub_cache:
        candidates.append(Path(hf_hub_cache))
    hf_home = os.environ.get('HF_HOME')
    if hf_home:
        candidates.append(Path(hf_home) / 'hub')
    xdg_cache = os.environ.get('XDG_CACHE_HOME')
    if xdg_cache:
        candidates.append(Path(xdg_cache) / 'huggingface/hub')
    candidates.append(Path.home() / '.cache/huggingface/hub')
    seen = set()
    unique = []
    for hub in candidates:
        if hub not in seen:
            seen.add(hub)
            unique.append(hub)
    return unique


def snapshot(repo):
    for hub in hub_dirs():
        cache = hub / ('models--istupakov--' + repo)
        ref = cache / 'refs/main'
        if ref.is_file():
            rev = ref.read_text().strip()
            if rev:
                path = cache / 'snapshots' / rev
                if path.is_dir():
                    return path
    raise FileNotFoundError(f'Missing local HF snapshot for {repo}')


def decode(body, content_type, fmt):
    mime = Message()
    mime['Content-Type'] = content_type
    kind = mime.get_content_type()
    if fmt not in (None, 'pcm16le'):
        raise ValueError('invalid_format')
    if kind == 'audio/wav' and not fmt:
        try:
            with wave.open(io.BytesIO(body), 'rb') as wav:
                if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (RATE, 1, 2):
                    raise ValueError('unsupported_wav')
                frames = wav.getnframes()
                pcm = wav.readframes(frames)
                if len(pcm) != frames * 2:
                    raise ValueError('invalid_wav')
        except (wave.Error, EOFError, struct.error, OverflowError, RuntimeError) as exc:
            raise ValueError('invalid_wav') from exc
    elif kind == 'audio/pcm' or (fmt == 'pcm16le' and kind == 'application/octet-stream'):
        if mime.get_param('rate', '16000') != '16000' or mime.get_param('channels', '1') != '1':
            raise ValueError('unsupported_pcm')
        pcm = body
    else:
        raise ValueError('unsupported_media_type')
    if len(pcm) % 2:
        raise ValueError('invalid_audio')
    return np.frombuffer(pcm, dtype='<i2').astype(np.float32) / np.float32(32768)


_PHANTOM_FILLERS = {'oh', 'uh', 'um', 'о', 'а', 'э', 'эм', 'ээ'}
_SPLIT_TAIL_WORDS = {
    'в', 'во', 'на', 'с', 'со', 'к', 'ко', 'по', 'и', 'что', 'для', 'от',
    'до', 'из', 'при', 'как', 'но', 'а', 'о', 'об', 'у', 'за', 'над', 'под',
    'без', 'про', 'или',
}


def stitch_segments(parts):
    """Join >=18 s VAD chunks cleanly without phantom fillers or broken prepositions."""
    cleaned = []
    for raw in parts:
        text = raw.strip()
        if not text:
            continue
        bare = re.sub(r'[.,!?;:…]+$', '', text).strip().lower()
        if bare in _PHANTOM_FILLERS and len(parts) > 1:
            continue
        if cleaned:
            prev = cleaned[-1]
            m = re.search(r'(?:^|\s)([A-Za-zА-Яа-яЁё]+)\.$', prev)
            if m and m.group(1).lower() in _SPLIT_TAIL_WORDS:
                first = text.split(None, 1)[0]
                if len(first) > 1 and first[0].isupper() and first[1:].islower():
                    text = text[0].lower() + text[1:]
                cleaned[-1] = prev[:-1]
        cleaned.append(text)
    return ' '.join(cleaned)


class Engine:
    def __init__(self, ttl):
        self.ttl = ttl
        self.model = self.vad = self.timer = None
        self.busy = False
        self.options = ort.SessionOptions()
        self.options.intra_op_num_threads = 4
        self.options.inter_op_num_threads = 1

    @staticmethod
    def resolve_snapshots():
        return snapshot('gigaam-v4-onnx'), snapshot('silero-vad-onnx')

    def load(self):
        if self.model is not None and self.vad is not None:
            return
        model_dir, vad_dir = self.resolve_snapshots()
        model = self.model
        if model is None:
            model = onnx_asr.load_model(MODEL, model_dir,
                                        quantization='int8', sess_options=self.options,
                                        providers=['CPUExecutionProvider'])
        vad = self.vad
        if vad is None:
            vad = onnx_asr.load_vad('silero-vad', vad_dir,
                                    sess_options=self.options, providers=['CPUExecutionProvider'])
        self.model = model
        self.vad = vad

    def recognize(self, samples):
        self.load()
        start = time.monotonic()
        # Silero's default 250 ms minimum drops short replies. On short recordings
        # use it only as a presence detector, never as a crop or an end-of-turn cue.
        options = dict(threshold=0.3, min_speech_duration_ms=32, speech_pad_ms=160,
                       min_silence_duration_ms=350, max_speech_duration_s=18)
        if not len(samples):
            text = ''
        elif len(samples) >= RATE * 18:
            parts = self.model.with_vad(self.vad, **options).recognize(samples, batch_size=1)
            text = stitch_segments([part.text for part in parts])
        elif next(self.vad.segment(samples, **options), None) is not None:
            text = self.model.recognize(samples).strip()
        else:
            text = ''
        return {'ok': True, 'text': text, 'noSpeech': not text,
                'durationMs': round(len(samples) * 1000 / RATE),
                'inferenceMs': round((time.monotonic() - start) * 1000)}

    def unload(self):
        self.model = self.vad = self.timer = None
        gc.collect()

    def arm(self):
        self.timer = asyncio.get_running_loop().call_later(self.ttl, self.unload)

    async def health(self, request):
        return web.json_response({
            'ok': True,
            'model': MODEL,
            'loaded': self.model is not None and self.vad is not None,
        })

    async def transcribe(self, request):
        if 'Content-Encoding' in request.headers:
            return error('unsupported_media_type', 415)
        if self.busy:
            return error('stt_busy', 429)
        self.busy = True
        deadline = asyncio.get_running_loop().time() + 35
        inference = None
        if self.timer:
            self.timer.cancel()
        try:
            try:
                async with asyncio.timeout(15):
                    body = await request.read()
                samples = decode(body, request.headers.get('Content-Type', 'application/octet-stream'),
                                 request.query.get('format'))
            except web.HTTPRequestEntityTooLarge:
                return error('audio_too_large', 413)
            except TimeoutError:
                return error('upload_timeout', 408)
            except ValueError as exc:
                return error(str(exc), 415 if str(exc).startswith('unsupported') else 400)
            # A request timeout cannot stop ONNX. Keep its slot until the thread
            # actually finishes, even if the caller has already disconnected.
            inference = asyncio.create_task(asyncio.to_thread(self.recognize, samples))
            inference.add_done_callback(self.finished)
            try:
                async with asyncio.timeout_at(deadline):
                    return web.json_response(await asyncio.shield(inference))
            except TimeoutError:
                return error('stt_busy', 503)
            except Exception:
                return error('inference_failed', 503)
        finally:
            if inference is None:
                self.finished(None)

    def finished(self, task):
        if task is not None and not task.cancelled():
            exc = task.exception()
            if exc is not None:
                if isinstance(exc, FileNotFoundError):
                    logging.error('Offline inference failed: %s: %s', type(exc).__name__, exc)
                else:
                    logging.error('Offline inference failed: %s', type(exc).__name__)
        self.busy = False
        self.arm()


def error(code, status):
    return web.json_response({'ok': False, 'error': code}, status=status)


@web.middleware
async def local_only(request, handler):
    if 'Origin' in request.headers or request.host not in ('127.0.0.1:7391', 'localhost:7391'):
        return error('forbidden', 403)
    return await handler(request)


async def application(args):
    engine = Engine(args.idle_ttl)
    engine.resolve_snapshots()
    if args.preload:
        await asyncio.to_thread(engine.load)
        engine.arm()
    app = web.Application(client_max_size=LIMIT + 1, middlewares=[local_only],
                          handler_args={'auto_decompress': False})
    app.router.add_get('/health', engine.health)
    app.router.add_post('/v1/stt', engine.transcribe)
    return app


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--preload', action='store_true')
    parser.add_argument('--idle-ttl', type=int, default=900, metavar='SECONDS')
    options = parser.parse_args()
    if options.idle_ttl < 1:
        parser.error('idle TTL must be positive')
    web.run_app(application(options), host='127.0.0.1', port=7391, access_log=None,
                print=lambda msg: print(msg, flush=True))
