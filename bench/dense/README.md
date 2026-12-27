# Native DenseRepr experiment

`og-dense` is a separate, unpublished Rust binary. It uses the same scanner,
extractor, generation store and output as `og`. Exact definitions come first,
then the two result lists take turns, starting with the nearest semantic hit.
A result that appears on both lists takes only one slot.

From the repository root, build once and download the pinned artifacts:

```sh
cargo build --release --target-dir target --manifest-path bench/dense/Cargo.toml
uv pip install --python 3.12 --target target/dense-runtime --no-deps onnxruntime==1.24.4
hf download f4roukb/denserepr-code-48M-EN-v1.2-matryoshka \
  --revision 1b571a8d5e957760bf881eba3958a02782da0ca8 \
  tokenizer.json onnx/model.onnx
```

The wheel supplies the native ONNX Runtime library. Searches don't invoke
Python or access the network. To use an existing runtime or model snapshot,
set `ORT_DYLIB_PATH` to the absolute library path and `DENSE_DIR` to the
snapshot directory. The model and tokenizer bytes are checked on load.

```sh
bench/dense/run 'how do I search without a model' ./src
bench/dense/run -n 3 --json 'ignore binary files' ./src
```

Start small: the first invocation builds the **entire directory**. Later
invocations refresh it and report how many blocks needed encoding. The
launcher uses `$XDG_CACHE_HOME/omengrep-dense` (default `~/.cache/omengrep-dense`)
or `DENSE_CACHE_DIR`, independent of the regular `og` cache.

This is for trying searches, not establishing absence. The vector channel
admits positive similarities without a calibrated relevance cutoff. JSON
scores are channel-local, not comparable across the two lists. The model
uses normalized 384-dimensional CLS vectors and a 768-token input window.
