# ビルドと配布

アプリの振る舞いそのものは `docs/spec.md`、検索エンジンの設計は `docs/search.md` を参照する。
このファイルはビルド構成・CI・リリース成果物だけを扱う。

## ビルド構成

- 既定フィーチャーは `syphon`。
- Windowsのビルドは`syphon`フィーチャーを無効化する（Syphon出力はmacOS限定のため）。
- Windowsのリリースビルドはコンソールウィンドウを出さない。この挙動は`docs/spec.md`の
  「プラットフォーム依存実装の分離」に記載する。

## 検証

- `cargo check`は実行中のOS側のみを検証する。もう一方のターゲットの検証はCIまたは実機で行う。
- 残作業は各ファイルの`TODO(windows)`に記載する。

## CI

- CIはmacOS（arm64）とWindows（x64）の両方をビルドする。配布物はmacOSが`.app`入りのDMG、Windowsが`.exe`とライセンス文書を入れたZIP。
- ワークフローは`.github/workflows/build-macos.yml`と`.github/workflows/build-windows.yml`。
- macOS の自動ビルドは `macos-15`、`macos-26`、`xcode-27`（macOS 27）の arm64 ランナーで実行する。
- `actions/upload-artifact`はアップロード対象を必ずZIPへまとめるため、ジョブ側でZIPを作らない。
  Windowsの配布物はフォルダのまま渡し、Actionsからのダウンロードが1層のZIPで完結するようにする。
  リリース添付用のZIPは`publish`ジョブで1層だけ作る。

## リリース

- `.github/workflows/release.yml`がバージョンタグの push で公開する。タグと`Cargo.toml`の`version`が一致しない場合は失敗する。
- macOS のリリースビルドは `xcode-27` ランナー（macOS 27、arm64）で行い、アプリと同梱の Syphon のデプロイメントターゲットを macOS 13.0 に指定する。
- リリースには、バージョン付きの配布物（`VJDownloader-<version>-macos-arm64.dmg` / `VJDownloader-<version>-windows-x64.zip`）と、内容が同一でバージョンを含まない別名（`VJDownloader-macos-arm64.dmg` / `VJDownloader-windows-x64.zip`）の両方を添付する。別名は`releases/latest/download/<固定名>`でREADMEから最新版へ直リンクするために必要で、バージョン付きは過去版の識別用に残す。

### アプリ内更新用の添付ファイル

- macOS は、署名済み `VJDownloader.app` のバンドル構造・実行権限・Syphon のリンクを保持した `VJDownloader-<version>-macos-arm64.zip` を添付する。Windows は既存のバージョン付き ZIP を共用する。
- 各 ZIP に `.sig` を添付する。署名は Ed25519 の生データ 64 バイト。署名対象はバージョン付きファイル名の UTF-8 バイト列、NUL 1 バイト、ZIP 本体の順に連結したもの。
- データ移行により旧版との互換性を維持できないリリースは、復元時の互換性が確認できるまで安定版のアプリ内更新として公開しない。

### 更新用の署名鍵

1. 管理者の安全な環境で `openssl genpkey -algorithm ED25519 -out update-private.pem` を実行する。秘密鍵を Git、配布物、ログへ入れず、アクセスを制限した暗号化バックアップを保管する。
2. GitHub Actions の Secret `VJDOWNLOADER_UPDATE_PRIVATE_KEY` に秘密鍵の PEM 全体を登録する。Variable `VJDOWNLOADER_UPDATE_PUBLIC_KEY` に `openssl pkey -in update-private.pem -pubout -outform DER | tail -c 32 | xxd -p -c 32` の出力を登録する。
3. タグのリリース前に、ビルドへ埋め込んだ公開鍵と署名に使う秘密鍵が一致し、両 ZIP の署名を検証できることをワークフローで確認する。署名の欠落や不一致がある場合は公開できない。開発ビルドで鍵を設定しない場合は、アプリ内更新を利用できない。
4. 秘密鍵の紛失・漏えい時は新しい鍵を生成し、Secret と Variable を更新する。旧鍵を埋め込んだ版は新しい署名を検証できないため、利用者には新しい公開鍵を組み込んだ版を公式 DMG / ZIP から手動導入するよう案内する。

### 更新の配布前検証と手動復旧

- macOS arm64 と Windows x64 の実機で、テスト鍵と連続する 2 バージョンを使い、確認、取得、再起動、初回描画、退避物の削除を通す。設定・動画・検索 DB が維持されること、作業中や別インスタンス起動中に適用が止まることを確認する。
- macOS では現行の ad-hoc 署名付きの配布物で、通常の手動導入後に更新されたアプリが起動できることを確認する。Gatekeeper によって起動できない場合は Developer ID 署名と公証の導入を検討する。
- 書き込み不可、容量不足、更新中断、Windows のファイルロック、新版の起動失敗を再現して確認する。更新の記録は `~/.vjdownloader/app-updates/work-*/update-log.txt`。交換後の旧版はインストール先と同じボリュームの `.vjdownloader-replacement-*` 配下に置かれる。
- 手動復旧ではアプリをすべて終了してから、同じバージョンの公式 DMG / ZIP を使ってアプリを入れ直す。退避物を使う場合は、ログに記録された元の場所へ、macOS は `.app` 全体、Windows は `previous` 配下の実行ファイルとライセンス文書を戻す。
