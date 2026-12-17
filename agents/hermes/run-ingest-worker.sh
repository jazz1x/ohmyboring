#!/usr/bin/env bash
# hermes 크론 출입구 — 20분 큐 일꾼. 틱 잠금·내놓기·드레인은 drudge distill worker 가 맡는다. 인자(--drain-only)는 그대로 넘긴다.
# /opt/data/.local/bin (the ~/.hermes mount) precedes /usr/local/bin on the container PATH, so the path is spelled out.
exec /usr/local/bin/drudge distill worker "$@"
