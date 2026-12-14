# KoeType の音声認識を比較する

新規設定は `gpt-transcribe` と `gpt-5.6-terra`。既存の選択はそのまま使う。旧設定の `gpt-realtime-whisper` では、Raw でライブ表示をオフにすると `gpt-4o-mini-transcribe` に切り替わる。ライブ表示時に Realtime が失敗した場合も、比較に使うのは実際に採用したモデル。

## オフラインで集計を確認する

次の値は動作確認用の架空データ。音声も API キーも使わない。リポジトリのルートで実行する。

```powershell
@'
[
  {"category":"ja","reference":"今日は晴れ。","results":{"gpt-4o-mini-transcribe":{"text":"今日は晴れ。","ms":320},"gpt-transcribe":{"text":"今日は晴れ。","ms":300}}},
  {"category":"numbers","reference":"合計123円","results":{"gpt-4o-mini-transcribe":{"text":"合計13円","ms":350},"gpt-transcribe":{"text":"合計１２３円","ms":380}}},
  {"category":"names","reference":"KoeType","results":{"gpt-4o-mini-transcribe":{"text":"KoeTypo","ms":340},"gpt-transcribe":{"text":"KoeType","ms":370}}},
  {"category":"mixed","reference":"APIを確認","results":{"gpt-4o-mini-transcribe":{"text":"APIを確認","ms":360},"gpt-transcribe":{"text":"API を確認","ms":390}}}
]
'@ | Set-Content -LiteralPath "$env:TEMP\koetype-asr-example.json" -Encoding utf8
node .\scripts\compare-asr.mjs "$env:TEMP\koetype-asr-example.json"
```

各行には同じ発話の正解と、全モデルの結果を入れる。対応するモデルは上記2種、`gpt-realtime-whisper`、`gpt-4o-transcribe`、`whisper-1`。集計結果には本文を含めない。実データの入力ファイルには本文が入るためリポジトリ外で管理し、共有しない。

- `cerPercent` は NFKC 正規化と空白除去後の文字単位の編集距離の合計を、正解文字数の合計で割った百分率。句読点と英字の大小は区別する。誤りが多いと100%を超える。空の認識結果は全文字の削除として扱う。
- `ms` には停止から認識確定までの同じ指標を使う。中央値は偶数件なら中央2値の平均、p95 は昇順の切り上げ順位。標本数も併記する。
- `usdPerMin` は採用モデルの音声1分あたりの概算。新規既定は $0.0045、旧 Raw のバッチは $0.003、従来のライブは $0.017。再試行や失敗した認識の料金は含まない。Polish の費用は別に比較する。

## 実測の手順

実 API の利用・録音の外部送信は事前承認後に限る。機密情報を含まない評価用音声を使い、本文や音声をログや Issue に載せない。

1. 日本語の通常文、日付・桁数・小数を含む数字、固有名詞、日英混在の4群で読み上げと正解を固定する。各群で短い間、長い間、連続発話、停止直前の語尾を含める。各条件で同じ音源・マイク・入力先・言語・辞書を使い、順序を交互にして複数回測る。起動直後と常駐後はファイルを分ける。
2. Raw で補正学習とスニペットの影響を避け、履歴の Raw と正解を照合する。デバッグ計測 `koetype_perf` の `realtime_wait_ms + batch_asr_ms` を `ms` に入れる。録音中に進んだ処理は含まない。`total_after_stop_ms` は貼り付けまでの別指標として記録する。ライブの失敗・代替経路は件数を別記し、同じ組み合わせが揃った行だけを比較する。冒頭・語尾の欠落、重複、順序、数字や固有名詞の誤りも目視する。
3. ライブの区切りは、以前の800 ms固定と、今回の発話後の無音約450 ms（最短1秒・連続時15秒）を同一音源で比較する。同一モデルの別条件はファイルを分け、共通のバッチ結果を対照にする。しきい値は仮設定で、雑音や小声での効果は未測定。
4. Polish は同じ Raw、プリセット、辞書でモデルだけを変え、`polish_ms` と語句の保持、意味の変化、原文へのフォールバックを比較する。Standard の概算は「入力トークン数 × 入力単価 ＋ 出力トークン数 × 出力単価」を100万で割る。Terra は $2 / $12、Sol は $5 / $30、Luna は $0.20 / $1.20。キャッシュ・長文割増などは含まない。

公式資料（2026年12月14日確認） [録音済み音声](https://developers.openai.com/api/docs/guides/speech-to-text)・[ライブの確定順](https://developers.openai.com/api/docs/guides/realtime-transcription)・[GPT-Transcribe](https://developers.openai.com/api/docs/models/gpt-transcribe)・[Realtime Whisper](https://developers.openai.com/api/docs/models/gpt-realtime-whisper)・[Terra](https://developers.openai.com/api/docs/models/gpt-5.6-terra)・[Sol](https://developers.openai.com/api/docs/models/gpt-5.6-sol)・[Luna](https://developers.openai.com/api/docs/models/gpt-5.6-luna)・[旧モデルの提供終了予定](https://developers.openai.com/api/docs/deprecations)。
