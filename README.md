# Volume App

Windowsのタスクバー上でマウスホイールやタッチパッドを操作し、システム音量を調整するTauri 2アプリです。

## 開発

```powershell
npm install
npm run dev
```

## 配布用ビルド

```powershell
# WebView2 Runtimeを利用するポータブル実行ファイル
npm run dist

# NSISインストーラー
npm run bundle
```

`npm run dist` の成果物は `src-tauri/target/release/volume-app.exe` に生成されます。

## 操作

- タスクバー上でマウスホイール: 音量調整
- タスクトレイなどタスクバー上にポインターを置き、高精度タッチパッドで2本指スワイプ: 上で音量アップ、下で音量ダウン
- タスクバー上で中クリック: ミュート切り替え
- トレイメニュー: 設定表示・終了
- 設定の「タッチパッドの移動距離」: 高精度タッチパッドの1本指によるポインター移動を、アプリの常駐中に「弱・中・強」の3段階で補正できます。「オフ」ではWindowsの設定どおりに動きます。
- OSDの音量バー: クリックした位置へ音量を変更

音量ステップとタッチパッドの移動距離はTauriのアプリ設定ディレクトリへ保存します。初回起動時は、既存Electron版の `%APPDATA%\\volume-app\\settings.json` があれば読み込みます。
