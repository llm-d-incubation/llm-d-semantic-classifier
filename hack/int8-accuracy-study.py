#!/usr/bin/env python3
"""Does INT8 cost ACCURACY, not just agreement?

Agreement with fp32 answers "did the answer change". It does not answer "did the
answer get worse" -- a flip can land on the correct label. This scores both
engines against GOLD, on the full eval set AND on the contested set, because
contested prompts sit on tier boundaries and that is precisely where a 4e-2
embedding perturbation decides differently.
"""
import json, pathlib, sys
import numpy as np, onnxruntime as ort
from tokenizers import Tokenizer

SRC = pathlib.Path("models/cost")
A = json.loads((SRC / "anchors.json").read_text()); A = A.get("anchors", A)
if isinstance(A, list): A = {d["label"]: d["examples"] for d in A}
LABELS = sorted(A)
tok = Tokenizer.from_file(str(SRC / "tokenizer.json"))

def rows(p):
    out = []
    for line in pathlib.Path(p).read_text().splitlines():
        if not line.strip(): continue
        r = json.loads(line)
        t = r.get("text") or r.get("prompt")
        y = r.get("tier") or r.get("label") or r.get("gold")
        if t and y in LABELS: out.append((t, y))
    return out

def embedder(p):
    so = ort.SessionOptions(); so.intra_op_num_threads=4
    s = ort.InferenceSession(str(p), so, providers=["CPUExecutionProvider"])
    def f(texts):
        o = []
        for t in texts:
            e = tok.encode(t); n = len(e.ids)
            h = s.run(None, {"input_ids": np.array([e.ids], dtype=np.int64),
                             "attention_mask": np.array([e.attention_mask], dtype=np.int64),
                             "token_type_ids": np.zeros((1, n), dtype=np.int64)})[0]
            m = np.array([e.attention_mask])[..., None].astype(np.float32)
            v = (h*m).sum(1)/np.clip(m.sum(1), 1e-9, None)
            o.append((v/np.linalg.norm(v))[0])
        return np.array(o)
    return f

def evaluate(f, data):
    proto = np.array([f(A[l]).mean(0) for l in LABELS])
    proto /= np.linalg.norm(proto, axis=1, keepdims=True)
    texts = [t for t, _ in data]; gold = np.array([LABELS.index(y) for _, y in data])
    pred = np.argmax(f(texts) @ proto.T, axis=1)
    acc = (pred == gold).mean()
    # majority-class baseline: accuracy alone flatters an imbalanced set
    _, cnt = np.unique(gold, return_counts=True)
    base = cnt.max()/len(gold)
    return acc, base, pred, gold

VARIANTS = [("fp32", SRC/"onnx"/"model.onnx"),
            ("INT8 per-channel QInt8", pathlib.Path("models/_q/dynamic_per-channel_QInt8.onnx"))]
for setname, path in [("GOLD (427)", "eval/cost-real-gold.jsonl"),
                      ("CONTESTED (168)", "eval/cost-real-contested.jsonl")]:
    data = rows(path)
    if not data:
        print(f"\n{setname}: no usable rows (label schema mismatch)"); continue
    print(f"\n=== {setname}  n={len(data)} ===")
    res = {}
    for name, p in VARIANTS:
        if not p.exists(): continue
        acc, base, pred, gold = evaluate(embedder(p), data)
        res[name] = (acc, pred)
        print(f"  {name:<26} accuracy {acc*100:6.2f}%   lift over majority {100*(acc-base):+6.2f}")
    if len(res) == 2:
        a = res["fp32"][1]; b = res["INT8 per-channel QInt8"][1]
        print(f"  {'agreement fp32 vs INT8':<26} {100*(a==b).mean():6.2f}%   "
              f"accuracy delta {100*(res['INT8 per-channel QInt8'][0]-res['fp32'][0]):+.2f} pts")
