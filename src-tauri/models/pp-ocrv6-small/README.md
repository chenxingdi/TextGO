# PP-OCRv6 small

Text detection and recognition models used by the built-in PaddleOCR engine for screenshot OCR.
They are embedded into the backend binary at compile time.

| File                  | Source                                                                                                                                  |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `det.onnx`, `det.yml` | [PaddlePaddle/PP-OCRv6_small_det_onnx](https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx) (`inference.onnx`, `inference.yml`) |
| `rec.onnx`, `rec.yml` | [PaddlePaddle/PP-OCRv6_small_rec_onnx](https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx) (`inference.onnx`, `inference.yml`) |

The recognition config contains the 18,708-character dictionary (simplified/traditional Chinese,
Latin letters, digits, punctuation and additional symbols). The model itself identifies the
script from the dictionary rather than taking a separate language setting.

Copyright PaddlePaddle Authors. Licensed under the
[Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0).

SHA-256:

```text
d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e  det.onnx
5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634  rec.onnx
```
