# Changelog

## 0.4.0

- ファイル読み込みエラーの文言を `File not found: <path>` から `Error reading file <path>: <OS error>` に変更。
- `upload --dry-run` の JSON 出力は `files: []` ではなく、送信予定のファイル名を `files[].name` に含める。

- `send -f -` と `upload --message-file` で標準入力やファイルから本文を読み込み。
- `upload -f` と `send --attach` で最大10ファイルを1投稿にまとめる。

## 0.3.0

- `upload` の `--channel` を任意にし、省略時はどこにも共有しない非公開アップロードに対応。
- `upload --blocks` / `--blocks-file` で本文とファイルをまとめて投稿できるように変更。
- `send --image`（複数指定可）と `--image-alt` を追加。png・jpg・jpeg・gif に対応し、画像の処理完了を待って本文とまとめて投稿。本文は3000文字ごとに分割し、画像を含む合計が50ブロックを超える場合はアップロード前に拒否。
- 画像付き送信の `invalid_blocks` を最大3回再試行。画像と予約送信の併用は書き込み前に拒否。
- 画像付き dry-run はローカル検証と投稿内容の表示のみ実行。
