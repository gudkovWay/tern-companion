import argparse
import asyncio
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gigaam_server  # noqa: E402


def make_snapshot(hub_dir: Path, repo: str, rev: str = 'abc123') -> Path:
    cache = hub_dir / f'models--istupakov--{repo}'
    (cache / 'refs').mkdir(parents=True, exist_ok=True)
    (cache / 'refs/main').write_text(f'{rev}\n')
    snap = cache / 'snapshots' / rev
    snap.mkdir(parents=True, exist_ok=True)
    return snap


class GigaamServerTest(unittest.TestCase):
    def test_snapshot_resolves_hf_hub_cache_hf_home_and_xdg_cache_home(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            hub_cache = root / 'direct-hub'
            hf_home = root / 'hf-home'
            xdg_cache = root / 'xdg-cache'
            fake_home = root / 'home'

            s_direct = make_snapshot(hub_cache, 'silero-vad-onnx', 'rev1')
            s_home = make_snapshot(hf_home / 'hub', 'gigaam-v4-onnx', 'rev2')
            s_xdg = make_snapshot(xdg_cache / 'huggingface/hub', 'only-xdg', 'rev3')

            env = {
                'HF_HUB_CACHE': str(hub_cache),
                'HF_HOME': str(hf_home),
                'XDG_CACHE_HOME': str(xdg_cache),
            }
            with mock.patch.dict(gigaam_server.os.environ, env, clear=True), \
                 mock.patch.object(gigaam_server.Path, 'home', return_value=fake_home):
                self.assertEqual(gigaam_server.snapshot('silero-vad-onnx'), s_direct)
                self.assertEqual(gigaam_server.snapshot('gigaam-v4-onnx'), s_home)
                self.assertEqual(gigaam_server.snapshot('only-xdg'), s_xdg)

    def test_snapshot_rejects_empty_ref_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / 'hub/models--istupakov--silero-vad-onnx'
            (cache / 'refs').mkdir(parents=True, exist_ok=True)
            (cache / 'refs/main').write_text('\n')
            (cache / 'snapshots').mkdir(parents=True, exist_ok=True)

            with mock.patch.dict(gigaam_server.os.environ, {'HF_HOME': str(root)}, clear=True), \
                 mock.patch.object(gigaam_server.Path, 'home', return_value=root / 'empty-home'):
                with self.assertRaises(FileNotFoundError):
                    gigaam_server.snapshot('silero-vad-onnx')

    def test_load_checks_both_snapshots_before_loading_either_model(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_snapshot(root / 'hub', 'gigaam-v4-onnx')
            engine = gigaam_server.Engine(900)

            with mock.patch.dict(gigaam_server.os.environ, {'HF_HOME': str(root)}, clear=True), \
                 mock.patch.object(gigaam_server.Path, 'home', return_value=root / 'empty-home'), \
                 mock.patch.object(gigaam_server.onnx_asr, 'load_model') as load_model, \
                 mock.patch.object(gigaam_server.onnx_asr, 'load_vad') as load_vad:
                with self.assertRaisesRegex(FileNotFoundError, 'silero-vad-onnx'):
                    engine.load()
                load_model.assert_not_called()
                load_vad.assert_not_called()
                self.assertIsNone(engine.model)
                self.assertIsNone(engine.vad)

    def test_load_does_not_leave_half_loaded_state_if_vad_load_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_snapshot(root / 'hub', 'gigaam-v4-onnx')
            make_snapshot(root / 'hub', 'silero-vad-onnx')
            engine = gigaam_server.Engine(900)

            with mock.patch.dict(gigaam_server.os.environ, {'HF_HOME': str(root)}, clear=True), \
                 mock.patch.object(gigaam_server.Path, 'home', return_value=root / 'empty-home'), \
                 mock.patch.object(gigaam_server.onnx_asr, 'load_model', return_value=object()), \
                 mock.patch.object(gigaam_server.onnx_asr, 'load_vad', side_effect=RuntimeError('vad boom')):
                with self.assertRaises(RuntimeError):
                    engine.load()
                self.assertIsNone(engine.model)
                self.assertIsNone(engine.vad)

    def test_health_requires_both_model_and_vad_for_loaded(self):
        engine = gigaam_server.Engine(900)
        engine.model = object()
        engine.vad = None
        resp = asyncio.run(engine.health(None))
        self.assertFalse(json.loads(resp.text)['loaded'])

        engine.vad = object()
        resp = asyncio.run(engine.health(None))
        self.assertTrue(json.loads(resp.text)['loaded'])

    def test_application_fails_fast_when_lazy_and_snapshot_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            make_snapshot(root / 'hub', 'gigaam-v4-onnx')
            args = argparse.Namespace(preload=False, idle_ttl=900)
            with mock.patch.dict(gigaam_server.os.environ, {'HF_HOME': str(root)}, clear=True), \
                 mock.patch.object(gigaam_server.Path, 'home', return_value=root / 'empty-home'):
                with self.assertRaisesRegex(FileNotFoundError, 'silero-vad-onnx'):
                    asyncio.run(gigaam_server.application(args))

    def test_finished_logs_file_not_found_detail_without_crashing(self):
        async def run():
            engine = gigaam_server.Engine(900)

            async def boom():
                raise FileNotFoundError('Missing local HF snapshot for silero-vad-onnx')

            task = asyncio.create_task(boom())
            with self.assertRaises(FileNotFoundError):
                await task
            with self.assertLogs(level='ERROR') as cm:
                engine.finished(task)
            if engine.timer:
                engine.timer.cancel()
            self.assertIn('FileNotFoundError: Missing local HF snapshot for silero-vad-onnx', cm.output[0])

        asyncio.run(run())

    def test_stitch_segments_removes_phantom_fillers_and_joins_split_preposition(self):
        parts = [
            'Привет, там в.',
            'Oh.',
            'Предпоследнем сообщении был план.',
        ]
        self.assertEqual(
            gigaam_server.stitch_segments(parts),
            'Привет, там в предпоследнем сообщении был план.',
        )
        self.assertEqual(gigaam_server.stitch_segments(['Oh.']), 'Oh.')
        self.assertEqual(
            gigaam_server.stitch_segments(['Открой файл.', 'Проверь тесты.']),
            'Открой файл. Проверь тесты.',
        )


if __name__ == '__main__':
    unittest.main()
