#!/usr/bin/env python3
"""Quantise the cost encoder several ways and measure embedding error for each.

The first INT8 attempt used dynamic per-TENSOR QInt8 and missed the parity gate
by 65x. Closing the question there was premature: per-tensor shares one scale
across an entire weight matrix, and per-CHANNEL -- one scale per output column --
is the standard fix, usually worth an order of magnitude. This tries the real
options before declaring quantisation unusable.
"""
import json, pathlib, shutil, sys
import numpy as np, onnxruntime as ort
from tokenizers import Tokenizer
from onnxruntime.quantization import quantize_dynamic, QuantType

SRC = pathlib.Path("models/cost")
TEXTS = json.loads(pathlib.Path("results/parity-texts.json").read_text())
tok = Tokenizer.from_file(str(SRC / "tokenizer.json"))
ENC = [tok.encode(t) for t in TEXTS]

def embed(model_path):
    s = ort.InferenceSession(str(model_path), providers=["CPUExecutionProvider"])
    out = []
    for e in ENC:
        n = len(e.ids)
        h = s.run(None, {"input_ids": np.array([e.ids], dtype=np.int64),
                         "attention_mask": np.array([e.attention_mask], dtype=np.int64),
                         "token_type_ids": np.zeros((1, n), dtype=np.int64)})[0]
        m = np.array([e.attention_mask])[..., None].astype(np.float32)
        v = (h * m).sum(1) / np.clip(m.sum(1), 1e-9, None)
        out.append((v / np.linalg.norm(v))[0])
    return np.array(out)

base = embed(SRC / "onnx" / "model.onnx")
print(f"{'variant':<34} {'max|delta|':>11} {'mean|delta|':>12} {'min cos':>9}  gate")
print(f"{'fp32 (reference)':<34} {'-':>11} {'-':>12} {'-':>9}")

work = pathlib.Path("models/_q"); work.mkdir(exist_ok=True)
VARIANTS = [
    ("dynamic per-tensor  QInt8",  dict(weight_type=QuantType.QInt8,  per_channel=False)),
    ("dynamic per-channel QInt8",  dict(weight_type=QuantType.QInt8,  per_channel=True)),
    ("dynamic per-tensor  QUInt8", dict(weight_type=QuantType.QUInt8, per_channel=False)),
    ("dynamic per-channel QUInt8", dict(weight_type=QuantType.QUInt8, per_channel=True)),
]
for name, kw in VARIANTS:
    dst = work / (name.replace(" ", "_") + ".onnx")
    try:
        quantize_dynamic(str(SRC / "onnx" / "model.onnx"), str(dst), **kw)
        q = embed(dst)
        d = np.abs(q - base)
        cos = np.sum(q * base, axis=1) / (np.linalg.norm(q,axis=1)*np.linalg.norm(base,axis=1))
        gate = "PASS" if d.max() < 1e-3 else "FAIL"
        print(f"{name:<34} {d.max():>11.3e} {d.mean():>12.3e} {cos.min():>9.6f}  {gate}")
    except Exception as ex:
        print(f"{name:<34} ERROR {type(ex).__name__}: {str(ex)[:50]}")
