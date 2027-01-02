---
slug: /
sidebar_position: 1
title: What is switchman
---

# switchman

switchman is a lightweight LLM router for people running local, open-source
models in a homelab: one binary and a small TOML file, no database, no admin
console. It proxies OpenAI-compatible `POST /v1/chat/completions` requests to
backends such as vLLM, Ollama and llama.cpp, and fails over between them only
until an attempt commits.

switchman is pre-alpha. The [source is on GitHub](https://github.com/stump-wtf/switchman).
