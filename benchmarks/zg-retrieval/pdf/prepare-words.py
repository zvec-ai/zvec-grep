"""Read frozen PDFs for scoring only; never invokes ZG or updates its corpus/index."""
import argparse
import hashlib
import json
from importlib.metadata import version
from pathlib import Path

import pdfplumber


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--lock", type=Path, required=True)
    parser.add_argument("--corpus", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    assert pdfplumber.__version__ == "0.11.4", "pinned reader: pdfplumber==0.11.4"
    assert version("pdfminer.six") == "20231228", "pinned reader: pdfminer.six==20231228"
    assert not args.output.exists(), "output must be new"
    lock = json.loads(args.lock.read_text())
    wanted = {}
    for task in lock["tasks"]:
        for target in task["targets"]:
            wanted.setdefault(target["path"], set()).add(target["page"])
    settings = dict(x_tolerance=3, y_tolerance=3, keep_blank_chars=False,
                    use_text_flow=False, split_at_punctuation=False,
                    expand_ligatures=True)
    data = {"schema_version": 1, "lock_sha256": sha256(args.lock),
            "reader": {"name": "pdfplumber", "version": pdfplumber.__version__,
                       "dependencies": {"pdfminer.six": version("pdfminer.six")},
                       "settings": settings}, "documents": [], "pages": []}
    for doc in lock["documents"]:
        if doc["path"] not in wanted:
            continue
        path = args.corpus / doc["path"]
        assert sha256(path) == doc["sha256"], f"PDF changed: {path}"
        data["documents"].append({"path": doc["path"], "sha256": doc["sha256"]})
        with pdfplumber.open(path) as pdf:
            assert len(pdf.pages) == doc["pages"]
            for number in sorted(wanted[doc["path"]]):
                page = pdf.pages[number - 1]
                assert page.rotation == 0, "rotated pages need an explicit transform"
                assert page.cropbox == page.mediabox, "cropped pages need an explicit transform"
                words = page.extract_words(**settings)
                data["pages"].append({"path": doc["path"], "page": number,
                    "width": page.width, "height": page.height,
                    "words": [{"text": w["text"], "box": [w["x0"] / page.width,
                        w["top"] / page.height, w["x1"] / page.width,
                        w["bottom"] / page.height]} for w in words]})
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n")
    print(f"{len(data['pages'])} original PDF pages read; {args.output}")


if __name__ == "__main__":
    main()
