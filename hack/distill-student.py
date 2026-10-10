#!/usr/bin/env python3
"""Distil the 6-layer cost encoder to 3 layers, and measure what it actually costs.

The layer-truncation experiment bounded distillation's SPEED upside at 1.98x.
It could not say what ACCURACY that costs, because truncated-without-retraining
models are meaningless. This trains a real student so the accuracy side is
measured rather than cited from DistilBERT's paper.

Feature distillation (MSE on the pooled, normalised embedding), not logit
distillation: llm-d-sc serves the EMBEDDING and ranks it against anchors, so the
embedding is the thing that has to survive. Matching logits of a head we do not
use would optimise the wrong output.

Student initialised from alternating teacher layers (0,2,4) -- a far better
start than random, and standard practice for depth reduction.
"""
import json, pathlib, time
import torch, torch.nn.functional as F
from transformers import AutoModel, AutoTokenizer

SRC = pathlib.Path("models/cost")
DEV = "mps" if torch.backends.mps.is_available() else "cpu"
EPOCHS, BS, LR = 3, 32, 5e-5

tok = AutoTokenizer.from_pretrained(str(SRC))
teacher = AutoModel.from_pretrained(str(SRC)).eval().to(DEV)
for p in teacher.parameters():
    p.requires_grad = False

student = AutoModel.from_pretrained(str(SRC))
keep = [0, 2, 4]
student.encoder.layer = torch.nn.ModuleList([student.encoder.layer[i] for i in keep])
student.config.num_hidden_layers = len(keep)
student = student.train().to(DEV)
print(f"teacher 6 layers -> student {len(keep)} layers (init from {keep}), device {DEV}")

texts = [json.loads(l)["text"] for l in pathlib.Path("train/cost.jsonl").read_text().splitlines() if l.strip()]
print(f"{len(texts)} training texts")

def pooled(model, enc):
    h = model(**enc).last_hidden_state
    m = enc["attention_mask"].unsqueeze(-1).float()
    v = (h * m).sum(1) / m.sum(1).clamp(min=1e-9)
    return F.normalize(v, dim=-1)

opt = torch.optim.AdamW(student.parameters(), lr=LR)
t0 = time.time()
for ep in range(EPOCHS):
    tot, n = 0.0, 0
    for i in range(0, len(texts), BS):
        batch = texts[i:i+BS]
        enc = tok(batch, truncation=True, max_length=128, padding=True, return_tensors="pt").to(DEV)
        with torch.no_grad():
            t = pooled(teacher, enc)
        s = pooled(student, enc)
        # 1 - cosine: the serving path compares by cosine, so train the metric
        # that is actually used rather than raw MSE.
        loss = (1 - (s * t).sum(-1)).mean()
        opt.zero_grad(); loss.backward(); opt.step()
        tot += loss.item() * len(batch); n += len(batch)
    print(f"  epoch {ep+1}/{EPOCHS}  mean 1-cos to teacher: {tot/n:.5f}  ({time.time()-t0:.0f}s)")

out = pathlib.Path("models/cost-distil"); out.mkdir(exist_ok=True)
student.eval().cpu().save_pretrained(str(out))
tok.save_pretrained(str(out))
for f in ["tokenizer.json", "modules.json", "anchors.json"]:
    src = SRC / f
    if src.exists(): (out / f).write_bytes(src.read_bytes())
(out / "1_Pooling").mkdir(exist_ok=True)
(out / "1_Pooling" / "config.json").write_bytes((SRC / "1_Pooling" / "config.json").read_bytes())
print(f"saved {out}")
