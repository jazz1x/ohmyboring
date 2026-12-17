#!/usr/bin/env bash
# hermes 크론 출입구 — 수리 판정. 잠금·제한 시간·토큰 읽기·한 줄 요약은 drudge card run 이 맡는다.
# /opt/data/.local/bin (the ~/.hermes mount) precedes /usr/local/bin on the container PATH, so the path is spelled out.
exec /usr/local/bin/drudge card run repair-judge
