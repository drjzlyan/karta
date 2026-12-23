# potion-base-8M

The built-in model for memory search: [minishlab/potion-base-8M](https://huggingface.co/minishlab/potion-base-8M)
at revision `bf8b056651a2c21b8d2565580b8569da283cab23`, by The Minish Lab, under the MIT license.
It is compiled into the program, so nothing is downloaded.

`model.safetensors` is the original shrunk to a quarter with `python3 shrink.py original.safetensors model.safetensors`
(original SHA-256: `f65d0f325faadc1e121c319e2faa41170d3fa07d8c89abd48ca5358d9a223de2`). The other files are unchanged.

A different model needs a new `NAME` and new scores in `src/built_in.rs`.
