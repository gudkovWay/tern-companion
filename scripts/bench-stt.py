#!/usr/bin/env python3
"""Score private local WAV/reference JSONL pairs without printing or storing transcripts."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'stt-worker'))
from gigaam_server import Engine, LIMIT, RATE, decode, np

NEGATIONS = {'не', 'нет', 'ни', 'нельзя', 'никогда', 'без', 'запрещено', 'not', 'no', 'never'}


def distance(left, right):
    row = list(range(len(right) + 1))
    for i, a in enumerate(left, 1):
        prev, row = row, [i]
        for j, b in enumerate(right, 1):
            row.append(min(row[-1] + 1, prev[j] + 1, prev[j - 1] + (a != b)))
    return row[-1]


def score(counts, reference, transcript):
    words, heard = [re.findall(r'\w+', text.casefold().replace('ё', 'е'))
                    for text in (reference, transcript)]
    chars = ''.join(words)
    expected, actual = [Counter(w for w in seq if w in NEGATIONS) for seq in (words, heard)]
    counts.update(clips=1, words=len(words), chars=len(chars), wordErrors=distance(words, heard),
                  charErrors=distance(chars, ''.join(heard)), negations=expected.total(),
                  retained=(expected & actual).total(), addedNegations=(actual - expected).total(),
                  background=int(not words), falseSpeech=int(not words and bool(heard)))


def report(c):
    def ratio(key, total):
        return c[key] / c[total] if c[total] else None
    return dict(c, wer=ratio('wordErrors', 'words'), cer=ratio('charErrors', 'chars'),
                negationRecall=ratio('retained', 'negations'))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path, help='JSONL: {"wav":"relative.wav","text":"..."}')
    parser.add_argument('--denoise', action='store_true', help='also score installed noisereduce')
    args = parser.parse_args()
    if args.denoise:
        try:
            import noisereduce
        except ImportError:
            parser.error('--denoise requires noisereduce in the worker venv')
    engine = Engine(ttl=900)
    results = {'baseline': Counter()}
    if args.denoise:
        results['denoised'] = Counter()
    with args.manifest.open(encoding='utf-8') as rows:
        for number, line in enumerate(rows, 1):
            try:
                item = json.loads(line)
                reference, path = item['text'], args.manifest.parent / item['wav']
                if not isinstance(reference, str) or not path.is_file() or path.stat().st_size > LIMIT:
                    raise ValueError
                samples = decode(path.read_bytes(), 'audio/wav', None)
            except (KeyError, TypeError, ValueError, OSError):
                parser.error(f'invalid reference or WAV at row {number}')
            score(results['baseline'], reference, engine.recognize(samples)['text'])
            if args.denoise:
                clean = noisereduce.reduce_noise(y=samples, sr=RATE, n_jobs=1) if len(samples) else samples
                if not np.isfinite(clean).all():
                    parser.error(f'non-finite denoiser output at row {number}')
                score(results['denoised'], reference, engine.recognize(clean.astype(np.float32, copy=False))['text'])
    if not results['baseline']:
        parser.error('empty manifest')
    print(json.dumps({key: report(value) for key, value in results.items()}, allow_nan=False))


if __name__ == '__main__':
    main()
