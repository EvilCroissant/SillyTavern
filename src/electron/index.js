import { app, BrowserWindow } from 'electron';
import path from 'path';
import { fileURLToPath } from 'url';
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { parseArgs } from 'node:util';

const { values } = parseArgs({
    args: process.argv.slice(2),
    options: { width: { type: 'string', default: '800' }, height: { type: 'string', default: '600' } },
    allowPositionals: true,
    strict: false,
});
const cliArguments = { width: Number(values.width), height: Number(values.height) };
let server;

/** @type {string} The URL to load in the window. */
let appUrl;

function createSillyTavernWindow() {
    if (!appUrl) {
        console.error('The server has not started yet.');
        return;
    }
    new BrowserWindow({
        height: cliArguments.height,
        width: cliArguments.width,
    }).loadURL(appUrl);
}

function startServer() {
    const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
    const name = process.platform === 'win32' ? 'sillytavern-rebuild.exe' : 'sillytavern-rebuild';
    const binary = [process.env.SILLYTAVERN_DESKTOP_BINARY, path.join(root, name),
        path.join(root, 'rust/target/release', name)].find(file => file && existsSync(file));
    const separator = process.argv.indexOf('--');
    const serverArgs = separator < 0 ? [] : process.argv.slice(separator + 1);
    const args = ['--desktop', '--global', ...serverArgs];
    const command = binary || 'cargo';
    const options = binary ? args : ['run', '--locked', '--release', '--manifest-path', 'rust/Cargo.toml', '--', ...args];
    server = spawn(command, options, { cwd: root, stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true });
    server.on('error', error => {
        console.error(error);
        app.exit(1);
    });
    server.on('exit', code => {
        server = undefined;
        app.exit(code ?? 1);
    });
    createInterface({ input: server.stdout }).on('line', line => {
        if (line.startsWith('SILLYTAVERN_READY=')) {
            appUrl = line.slice('SILLYTAVERN_READY='.length);
            createSillyTavernWindow();
        } else {
            console.log(line);
        }
    });
}

app.on('before-quit', event => {
    if (server) {
        event.preventDefault();
        server.stdin.end();
    }
});

app.whenReady().then(() => {
    app.on('activate', () => {
        if (BrowserWindow.getAllWindows().length === 0) {
            createSillyTavernWindow();
        }
    });

    startServer();
});

app.on('window-all-closed', () => {
    if (process.platform !== 'darwin') {
        app.quit();
    }
});
