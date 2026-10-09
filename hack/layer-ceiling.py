#!/usr/bin/env python3
"""What is the SPEED CEILING a distilled student could reach?

Distillation means training a new model, which is out of scope for a runtime
change -- but its upside is bounded by what a shallower encoder costs to run,
and that is measurable in minutes instead of days. Exporting truncated variants
says how much a 3- or 4-layer student could possibly buy. If the answer is less
than INT8 already gives for free, distillation is not worth a training project.

These truncated models are NOT accurate (no retraining); only their timing is
meaningful.
"""
import pathlib, time, json
import numpy as np, torch, onnxruntime as ort
from transformers import AutoModel
from tokenizers import Tokenizer

SRC = pathlib.Path("models/cost")
tok = Tokenizer.from_file(str(SRC / "tokenizer.json"))
TEXTS = json.loads(pathlib.Path("results/parity-texts.json").read_text())
ENC = [tok.encode(t) for t in TEXTS]
out = pathlib.Path("models/_layers"); out.mkdir(exist_ok=True)

def export(n_layers):
    p = out / f"L{n_layers}.onnx"
    if p.exists(): return p
    m = AutoModel.from_pretrained(str(SRC)).eval()
    m.encoder.layer = torch.nn.ModuleList(list(m.encoder.layer)[:n_layers])
    m.config.num_hidden_layers = n_layers
    ids = torch.tensor([[2, 5, 6, 7, 3]])
    torch.onnx.export(m, (ids, torch.ones_like(ids), torch.zeros_like(ids)), str(p),
        input_names=["input_ids","attention_mask","token_type_ids"],
        output_names=["last_hidden_state"],
        dynamic_axes={k:{0:"b",1:"s"} for k in
            ["input_ids","attention_mask","token_type_ids","last_hidden_state"]},
        opset_version=18, do_constant_folding=True)
    return p

def bench(p):
    so = ort.SessionOptions(); so.intra_op_num_threads = 1
    s = ort.InferenceSession(str(p), so, providers=["CPUExecutionProvider"])
    feeds = [{"input_ids": np.array([e.ids], dtype=np.int64),
              "attention_mask": np.array([e.attention_mask], dtype=np.int64),
              "token_type_ids": np.zeros((1, len(e.ids)), dtype=np.int64)} for e in ENC]
    for f in feeds: s.run(None, f)
    t0 = time.perf_counter(); n = 0
    for _ in range(6):
        for f in feeds: s.run(None, f); n += 1
    return n / (time.perf_counter() - t0)

base = None
print(f"{'layers':>7} {'rows/s':>10} {'vs 6-layer':>12}  (timing only; untrained)")
for n in [6, 4, 3, 2]:
    r = bench(export(n))
    if base is None: base = r
    print(f"{n:>7} {r:>10.1f} {r/base:>11.2f}x")
