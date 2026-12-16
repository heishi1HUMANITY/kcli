---
name: kcli-codebase-intel
description: Use kcli for 1-turn codebase orientation, deep symbol/ticket inspection, exhaustive search, and OKF v0.3 knowledge upkeep.
---

## コードベース調査と知識蓄積ルール

- 新規箇所の調査を始める際は、個別に `grep` する前に必ず `kcli brief "<調査したい機能・用語>"` を1回実行して全体地図（OKF知識・起点コード・DB・重要履歴）を取得すること。
- 深掘りは `kcli inspect <対象1> <対象2>...` でまとめて行い、網羅検索が必要な場合のみ `kcli find` を使うこと。
- 調査で新たに判明した仕様・エッジケース・用語対応は `knowledge/` 配下の OKF ファイル（`kcli kb write` またはファイル編集＋`kcli kb anchor`）へ積極的に記録・更新すること。
