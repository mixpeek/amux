#!/usr/bin/env python3
"""Build the two small model files amux_photos.py reads, from google/siglip2-base-patch16-224 (Apache 2.0).

    python3 scripts/photos/build_amux_photos.py --model <folder of the Hugging Face model> --out <folder>

Needs torch, transformers, onnx and onnxruntime, for this step only. Weights become 8-bit and the arithmetic between them
stays in floats. Do not swap in quantize_dynamic for the MatMuls: its files are the same size and it broke the photo half
(F2 0.204 against 0.734, 2026-12-24). Score any new build before using it.
"""
import argparse, os, shutil
import onnx, torch
from onnxruntime.quantization import QuantType, quantize_dynamic
from onnxruntime.quantization.matmul_nbits_quantizer import DefaultWeightOnlyQuantConfig, MatMulNBitsQuantizer
from transformers import AutoModel


class Half(torch.nn.Module):
    def __init__(self, model, photo):
        super().__init__()
        self.model, self.photo = model, photo  # registered, so its weights are exported as weights and can be made 8-bit

    def forward(self, x):
        v = self.model.get_image_features(pixel_values=x) if self.photo else self.model.get_text_features(input_ids=x)
        return torch.nn.functional.normalize(v, dim=-1)


def main():
    a = argparse.ArgumentParser(); a.add_argument("--model", required=True); a.add_argument("--out", required=True); a = a.parse_args()
    os.makedirs(a.out, exist_ok=True)
    m = AutoModel.from_pretrained(a.model, attn_implementation="eager").eval().requires_grad_(False)
    for name, photo, x, arg in (("photo", True, torch.rand(1, 3, 224, 224), "pixel_values"), ("text", False, torch.ones(1, 64, dtype=torch.long), "input_ids")):
        work = os.path.join(a.out, "work-" + name); os.makedirs(work, exist_ok=True)
        full, words, out = os.path.join(work, "full.onnx"), os.path.join(work, "words.onnx"), os.path.join(a.out, name + ".int8.onnx")
        with torch.no_grad():
            torch.onnx.export(Half(m, photo), (x,), full, input_names=[arg], output_names=["vector"], dynamic_axes={arg: {0: "n"}, "vector": {0: "n"}}, opset_version=17)
        if not photo:  # the word table, most of this half
            quantize_dynamic(full, words, weight_type=QuantType.QInt8, op_types_to_quantize=["Gather"]); full = words
        q = MatMulNBitsQuantizer(onnx.load(full), algo_config=DefaultWeightOnlyQuantConfig(block_size=128, is_symmetric=True, bits=8, accuracy_level=4))
        q.process(); q.model.save_model_to_file(out, False); shutil.rmtree(work)
        print(name, round(os.path.getsize(out) / 1e6), "MB")
    shutil.copy(os.path.join(a.model, "tokenizer.json"), a.out)
    shutil.copy(os.path.join(os.path.dirname(os.path.abspath(__file__)), "amux_photos_words.json"), os.path.join(a.out, "words.json"))


if __name__ == "__main__":
    main()
