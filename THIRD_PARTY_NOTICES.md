# Third-Party Notices

Anthobrowse itself is licensed under the MIT License (see [LICENSE](LICENSE)).

The optional `perception` Cargo feature (`--features perception`, under `src/perception/`)
incorporates code ported and adapted from upstream open-source work licensed under the
**Apache License, Version 2.0**, and supports externally downloaded model artifacts whose
licenses are reproduced below.

Modified/ported files carry an SPDX header (`Apache-2.0`) describing their origin and
modifications pursuant to Apache License 2.0, Section 4.

## Trademark Notice

Product names, model names, and trademarks mentioned below (including "Cyclade" and
"Cyclade-1") belong to their respective owners and are referenced strictly for factual
attribution and compatibility with external model files, as permitted by Apache License 2.0,
Section 6. Anthobrowse is not affiliated with or endorsed by those projects.

---

## 1. Cyclade (Apache License, Version 2.0)

Portions of `src/perception/tokenizer.rs`, `src/perception/engine.rs`, and the tensor-contract
feature alignment in `src/perception/probe.rs` are adapted from the Cyclade project
(<https://github.com/cyclade-ai/cyclade>, <https://cyclade.ai>), modified and rewritten in
Rust for integration with Anthobrowse's 0-FPS headless browser engine.

Reproduced `NOTICE` from upstream:

> Cyclade
> Copyright 2026 Cyclade Contributors
>
> This product includes software developed by the Cyclade project
> (https://cyclade.ai), licensed under the Apache License, Version 2.0.

Full license text: <https://www.apache.org/licenses/LICENSE-2.0>

---

## 2. minishlab/potion-multilingual-128M (MIT License)

The external multilingual tokenizer vocabulary (`potion101_32k/potion101_vocab.json`) supported
by `src/perception/tokenizer.rs` is derived from `minishlab/potion-multilingual-128M`
(<https://huggingface.co/minishlab/potion-multilingual-128M>).

> MIT License
>
> Copyright (c) Minish Lab
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all
> copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

---

## 3. ONNX Runtime (MIT License)

The optional `perception` feature uses the `ort` Rust wrapper (`MIT OR Apache-2.0`) and
ONNX Runtime (`MIT License`, Microsoft Corporation).
