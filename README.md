# ssh-buddy

A Rust and GPUI desktop SSH client. Each saved profile has its own terminal, file trees and transfer queue.

## Connect

Open ssh-buddy, enter a host, port and username, then choose a private key or leave the key field empty to use your SSH agent. **Save profile** stores the connection details. **Connect** saves and opens the session. On first connection, compare the displayed host fingerprint with the server owner's fingerprint before accepting. Profiles and trusted host keys are stored in the user configuration directory under `ssh-buddy`. Key passphrases are used only in memory.

To edit a profile, select its tab, click **Disconnect** if it is connected, change the fields and click **Save profile**. To delete it, click **Delete profile** and confirm in the dialog. Trusted host keys are kept when a profile is deleted.

## Files and terminal

Use **Folder…** to choose the local folder or **↑** to go up one level. Each profile remembers its last local folder and restores it when you reopen the app.

Click a folder to expand or collapse it. Drag a file onto a folder in the opposite tree, or double-click a file to transfer it into the directory shown at the top of the opposite pane. You can also drop files from Explorer onto the remote tree. **Refresh** reloads the listing. **Delete** removes the selected file or folder, including everything inside a folder, after you confirm. Deletes are permanent: local files skip the Recycle Bin. The queue copies individual files and reports destination collisions. The server needs to support SFTP for file browsing and transfers.

Drag the horizontal dividers to resize the terminal, file browsers and queue. Drag the divider between the trees to change their widths. The remote terminal follows the panel size. Click the terminal to type. Use Ctrl+Shift+V to paste and Shift+Page Up or Shift+Page Down for scrollback. Switching tabs keeps the shell and transfers running.

## Build

Run `cargo dev` to build and launch ssh-buddy. Run `cargo release` to build the optimized executable in `target/release`.

Both aliases enable the OpenSSL key backend. On x64 Windows with MSVC, the project defaults to the static OpenSSL libraries in `C:\Program Files\OpenSSL-Win64`. If your installation differs, override the target-specific environment variables listed in `.cargo/config.toml`.

## License

ssh-buddy is licensed under the [MIT License](LICENSE).
The bundled JetBrains Mono font is licensed under the [SIL Open Font License](assets/OFL.txt).
