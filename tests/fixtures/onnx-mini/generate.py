#!/usr/bin/env python3
"""Build the tiny BERT fixture that lets ONNX parity run in CI with no download.

A real checkpoint would be ~90 MB and need network access, so the ONNX path would
only ever be tested by hand -- which is how an encoder backend ends up shipping
untested. This is a genuine BertModel (2 layers, 2 heads, hidden 32) over a
40-token vocab, exported BOTH ways from ONE set of weights: `model.safetensors`
for candle, `onnx/model.onnx` for ONNX Runtime. Identical weights are the whole
point; parity between two different initialisations would prove nothing.

Regenerate with: python3 tests/fixtures/onnx-mini/generate.py
"""
import json, pathlib, torch
from transformers import BertConfig, BertModel

HERE = pathlib.Path(__file__).parent
VOCAB = ["[PAD]", "[UNK]", "[CLS]", "[SEP]", "[MASK]"] + [f"t{i}" for i in range(35)]

cfg = BertConfig(
    vocab_size=len(VOCAB), hidden_size=32, num_hidden_layers=2,
    num_attention_heads=2, intermediate_size=64, max_position_embeddings=64,
    type_vocab_size=2,
)
torch.manual_seed(0)
model = BertModel(cfg).eval()

(HERE / "config.json").write_text(json.dumps(json.loads(cfg.to_json_string()), indent=1))
from safetensors.torch import save_file
sd = {k: v.contiguous() for k, v in model.state_dict().items() if not k.endswith("position_ids")}
save_file(sd, str(HERE / "model.safetensors"))

(HERE / "1_Pooling").mkdir(exist_ok=True)
(HERE / "1_Pooling" / "config.json").write_text(json.dumps({
    "word_embedding_dimension": 32, "pooling_mode_cls_token": False,
    "pooling_mode_mean_tokens": True,
}, indent=1))

# BatchLongest, like every production ModelCar here -- so the fixture exercises
# the same no-padding-at-batch-1 path the service actually takes.
(HERE / "tokenizer.json").write_text(json.dumps({
    "version": "1.0", "truncation": {"direction": "Right", "max_length": 32,
        "strategy": "LongestFirst", "stride": 0},
    "padding": {"strategy": "BatchLongest", "direction": "Right",
        "pad_to_multiple_of": None, "pad_id": 0, "pad_type_id": 0, "pad_token": "[PAD]"},
    "added_tokens": [], "normalizer": {"type": "BertNormalizer", "clean_text": True,
        "handle_chinese_chars": True, "strip_accents": None, "lowercase": True},
    "pre_tokenizer": {"type": "BertPreTokenizer"},
    "post_processor": {"type": "TemplateProcessing",
        "single": [{"SpecialToken": {"id": "[CLS]", "type_id": 0}},
                   {"Sequence": {"id": "A", "type_id": 0}},
                   {"SpecialToken": {"id": "[SEP]", "type_id": 0}}],
        "pair": [], "special_tokens": {
            "[CLS]": {"id": "[CLS]", "ids": [2], "tokens": ["[CLS]"]},
            "[SEP]": {"id": "[SEP]", "ids": [3], "tokens": ["[SEP]"]}}},
    "decoder": {"type": "WordPiece", "prefix": "##", "cleanup": True},
    "model": {"type": "WordPiece", "unk_token": "[UNK]", "continuing_subword_prefix": "##",
        "max_input_chars_per_word": 100, "vocab": {t: i for i, t in enumerate(VOCAB)}},
}, indent=1))

onnx_dir = HERE / "onnx"; onnx_dir.mkdir(exist_ok=True)
ids = torch.tensor([[2, 5, 6, 7, 3]])
args = (ids, torch.ones_like(ids), torch.zeros_like(ids))
torch.onnx.export(
    model, args, str(onnx_dir / "model.onnx"),
    input_names=["input_ids", "attention_mask", "token_type_ids"],
    output_names=["last_hidden_state"],
    dynamic_axes={n: {0: "batch", 1: "seq"} for n in
                  ["input_ids", "attention_mask", "token_type_ids", "last_hidden_state"]},
    opset_version=18, do_constant_folding=True,
)
print("fixture written:",
      *(f"{p.name}={p.stat().st_size/1024:.0f}KB" for p in
        [HERE / "model.safetensors", onnx_dir / "model.onnx"]))
