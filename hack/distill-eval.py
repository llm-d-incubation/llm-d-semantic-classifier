import json, pathlib, time
import numpy as np, onnxruntime as ort
from tokenizers import Tokenizer
TEA = pathlib.Path("models/cost"); STU = pathlib.Path("models/cost-distil")
A = json.loads((TEA/"anchors.json").read_text()); A = A.get("anchors", A)
if isinstance(A, list): A = {d["label"]: d["examples"] for d in A}
LAB = sorted(A)
def rows(p):
    out=[]
    for l in pathlib.Path(p).read_text().splitlines():
        if not l.strip(): continue
        r=json.loads(l); t=r.get("text"); y=r.get("tier")
        if t and y in LAB: out.append((t,y))
    return out
def emb(model_dir, graph):
    tok=Tokenizer.from_file(str(model_dir/"tokenizer.json"))
    so=ort.SessionOptions(); so.intra_op_num_threads=1
    s=ort.InferenceSession(str(graph),so,providers=["CPUExecutionProvider"])
    def f(ts):
        o=[]
        for t in ts:
            e=tok.encode(t); n=len(e.ids)
            h=s.run(None,{"input_ids":np.array([e.ids],dtype=np.int64),
                "attention_mask":np.array([e.attention_mask],dtype=np.int64),
                "token_type_ids":np.zeros((1,n),dtype=np.int64)})[0]
            m=np.array([e.attention_mask])[...,None].astype(np.float32)
            v=(h*m).sum(1)/np.clip(m.sum(1),1e-9,None); o.append((v/np.linalg.norm(v))[0])
        return np.array(o)
    return f
def acc(f,data):
    pr=np.array([f(A[l]).mean(0) for l in LAB]); pr/=np.linalg.norm(pr,axis=1,keepdims=True)
    g=np.array([LAB.index(y) for _,y in data])
    p=np.argmax(f([t for t,_ in data])@pr.T,axis=1)
    return (p==g).mean()
def speed(model_dir,graph):
    tok=Tokenizer.from_file(str(model_dir/"tokenizer.json"))
    so=ort.SessionOptions(); so.intra_op_num_threads=1
    s=ort.InferenceSession(str(graph),so,providers=["CPUExecutionProvider"])
    T=json.loads(pathlib.Path("results/parity-texts.json").read_text())
    F=[{"input_ids":np.array([e.ids],dtype=np.int64),
        "attention_mask":np.array([e.attention_mask],dtype=np.int64),
        "token_type_ids":np.zeros((1,len(e.ids)),dtype=np.int64)} for e in (tok.encode(t) for t in T)]
    for x in F: s.run(None,x)
    t0=time.perf_counter(); n=0
    for _ in range(6):
        for x in F: s.run(None,x); n+=1
    return n/(time.perf_counter()-t0)
V=[("teacher 6L fp32",TEA,TEA/"onnx"/"model.onnx"),
   ("student 3L fp32",STU,STU/"onnx"/"model.onnx")]
print(f"{'variant':<20} {'rows/s':>9} {'speed':>7} {'gold':>8} {'contested':>11}")
base=None
for nm,d,g in V:
    sp=speed(d,g)
    if base is None: base=sp
    a1=acc(emb(d,g),rows("eval/cost-real-gold.jsonl"))
    a2=acc(emb(d,g),rows("eval/cost-real-contested.jsonl"))
    print(f"{nm:<20} {sp:>9.1f} {sp/base:>6.2f}x {a1*100:>7.2f}% {a2*100:>10.2f}%")

from math import comb
def preds(f,data):
    pr=np.array([f(A[l]).mean(0) for l in LAB]); pr/=np.linalg.norm(pr,axis=1,keepdims=True)
    g=np.array([LAB.index(y) for _,y in data])
    return np.argmax(f([t for t,_ in data])@pr.T,axis=1), g
def mcnemar(a,b,g):
    ao,bo=a==g,b==g
    n01=int((ao&~bo).sum()); n10=int((~ao&bo).sum()); n=n01+n10
    if n==0: return n01,n10,1.0
    k=min(n01,n10)
    return n01,n10,min(1.0,2*sum(comb(n,i) for i in range(k+1))/(2**n))
print("\n=== teacher vs distilled student, McNemar exact ===")
for nm,path in [("gold","eval/cost-real-gold.jsonl"),("contested","eval/cost-real-contested.jsonl")]:
    d=rows(path)
    pa,g=preds(emb(TEA,TEA/"onnx"/"model.onnx"),d)
    pb,_=preds(emb(STU,STU/"onnx"/"model.onnx"),d)
    n01,n10,p=mcnemar(pa,pb,g)
    print(f"  {nm:<10} teacher-only-right={n01:3d}  student-only-right={n10:3d}  p={p:.4f}  "
          f"-> {'NO significant difference' if p>0.05 else 'SIGNIFICANT'}")
