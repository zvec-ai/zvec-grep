"""Build source-only Gold text spans, retaining every Gold-selected word."""
import argparse
import hashlib
import json
from importlib.metadata import version
from pathlib import Path
import pdfplumber


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def contains(word, box):
    x = (word['box'][0] + word['box'][2]) / 2
    y = (word['box'][1] + word['box'][3]) / 2
    return box[0] <= x <= box[2] and box[1] <= y <= box[3]


def main():
    parser = argparse.ArgumentParser()
    for name in ['lock', 'words', 'corpus', 'output']:
        parser.add_argument('--'+name, type=Path, required=True)
    parser.add_argument('--visual-reference', type=Path)
    args = parser.parse_args()
    assert not args.output.exists(), 'output must be new'
    assert pdfplumber.__version__ == '0.11.4'
    assert version('pdfminer.six') == '20231228'
    lock = json.loads(args.lock.read_text())
    words = json.loads(args.words.read_text())
    assert words['lock_sha256'] == digest(args.lock)
    by_page = {(p['path'], p['page']): p for p in words['pages']}
    flows = {}
    for doc in lock['documents']:
        needed = sorted(n for path, n in by_page if path == doc['path'])
        if not needed:
            continue
        path = args.corpus/doc['path']
        assert digest(path) == doc['sha256']
        with pdfplumber.open(path) as pdf:
            for n in needed:
                page = pdf.pages[n-1]
                chars = [{'box': [c['x0']/page.width, c['top']/page.height,
                                  c['x1']/page.width, c['bottom']/page.height]}
                         for c in page.chars if c['text'].strip()]
                words_on_page = by_page[(doc['path'], n)]['words']
                positions = []
                for i, word in enumerate(words_on_page):
                    positions.append((next((j for j, c in enumerate(chars) if contains(c, word['box'])), None), i))
                assert all(p is not None for p, i in positions), 'word has no source character'
                flows[(doc['path'], n)] = [i for p, i in sorted(positions)]
    tasks = []
    for task in lock['tasks']:
        targets = []
        for target in task['targets']:
            page = by_page[(target['path'], target['page'])]
            flow = flows[(target['path'], target['page'])]
            alternatives = []
            for alt in target['alternatives']:
                boxes = []
                for box in alt['boxes']:
                    original = {i for i, w in enumerate(page['words']) if contains(w, box)}
                    selected = set(original)
                    # Complete a physical line-break word if Gold starts/ends
                    # inside it. This adds the rest of that same word, never
                    # removes a selected word or tolerates arbitrary substrings.
                    for left, right in zip(flow, flow[1:]):
                        a, b = page['words'][left], page['words'][right]
                        wrapped = (a['text'].endswith('-') and len(a['text']) > 1
                                   and a['text'][-2].isalpha() and b['text'][0].isalpha()
                                   and b['box'][1] > a['box'][1] + .002)
                        if wrapped and (left in selected or right in selected):
                            selected.update([left, right])
                    groups, group = [], []
                    for i in flow:
                        if i in selected:
                            group.append(i)
                        elif group:
                            groups.append(group)
                            group = []
                    if group:
                        groups.append(group)
                    spans = [{'word_indices': group,
                              'text': ' '.join(page['words'][i]['text'] for i in group)}
                             for group in groups]
                    assert sum(len(s['word_indices']) for s in spans) == len(selected)
                    boxes.append({'box': box, 'word_count': len(selected),
                                  'original_word_count': len(original),
                                  'boundary_completion': [{'index': i, **page['words'][i]} for i in sorted(selected-original)],
                                  'spans': spans,
                                  'status': 'verified_geometry' if selected else 'unknown',
                                  'reason': None if selected else 'empty_native_text'})
                alternatives.append({'annotator': alt['annotator'], 'boxes': boxes})
            targets.append({'path': target['path'], 'page': target['page'], 'alternatives': alternatives})
        tasks.append({'id': task['id'], 'targets': targets})
    out = {'schema_version': 1, 'lock_sha256': digest(args.lock), 'words_sha256': digest(args.words),
           'reader': {'pdfplumber': pdfplumber.__version__, 'pdfminer.six': version('pdfminer.six'), 'laparams': None},
           'span_rule': 'all-Gold-word-centers-in-original-character-flow; contiguous-selected-runs; source-verified-wrap-word-completion; no-retrieved-boundaries',
           'tasks': tasks}
    if args.visual_reference:
        review = json.loads(args.visual_reference.read_text())
        applied = []
        for entry in review['entries']:
            uses = 0
            for task in tasks:
                for target in task['targets']:
                    if (target['path'], target['page']) != (entry['path'], entry['page']):
                        continue
                    for alt in target['alternatives']:
                        for box in alt['boxes']:
                            if box['box'] != entry['box']:
                                continue
                            assert box['status'] == 'unknown' and box['word_count'] == 0
                            assert entry['text'].strip()
                            box.update(status='verified_visual', reason=None,
                                       spans=[{'word_indices': [], 'text': entry['text'], 'visual': True}],
                                       transcribed_word_count=len(entry['text'].split()),
                                       transcription=entry)
                            uses += 1
            assert uses, 'visual reference did not match a frozen Gold box'
            applied.append({'path': entry['path'], 'page': entry['page'], 'box': entry['box'], 'uses': uses})
        out['visual_reference'] = {'sha256': digest(args.visual_reference), 'reviewer': review['reviewer'], 'applied': applied}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(out, ensure_ascii=False, indent=2)+'\n')
    unknown = [(t['id'], p['page'], a['annotator'], i, b['reason'])
               for t in tasks for p in t['targets'] for a in p['alternatives'] for i, b in enumerate(a['boxes']) if b['status']=='unknown']
    print(json.dumps({'targets': sum(len(t['targets']) for t in tasks), 'unknown_boxes': unknown}, ensure_ascii=False))


if __name__ == '__main__':
    main()
