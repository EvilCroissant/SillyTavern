// The Rust server owns authentication, configuration and plugin discovery.
// This adapter supplies the Express objects used by existing server plugins.
import { Buffer } from 'node:buffer';
import { once } from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import { isIPv4, isIPv6 } from 'node:net';
import process from 'node:process';
import readline from 'node:readline';
import { pathToFileURL } from 'node:url';
import express from 'express';
import multer from 'multer';
import onHeaders from 'on-headers';
import { USER_DIRECTORY_TEMPLATE, UPLOADS_DIRECTORY } from './constants.js';
import { serverEvents, EVENT_NAMES } from './server-events.js';
import { forwardRouteRejections, routeErrorMiddleware } from './middleware/routeErrors.js';

const messages = readline.createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const init = JSON.parse((await messages.next()).value);
globalThis.DATA_ROOT = init.dataRoot;
globalThis.COMMAND_LINE_ARGS = {
    ...init.commandLineArgs,
    dataRoot: init.dataRoot,
    configPath: init.configPath,
    getIPv4ListenUrl() {
        const host = isIPv4(this.listenAddressIPv4) ? this.listenAddressIPv4 : '0.0.0.0';
        return new URL(`${this.ssl ? 'https' : 'http'}://${this.listen ? host : '127.0.0.1'}:${this.port}`);
    },
    getIPv6ListenUrl() {
        const host = isIPv6(this.listenAddressIPv6) ? `[${this.listenAddressIPv6}]` : '[::]';
        return new URL(`${this.ssl ? 'https' : 'http'}://${this.listen ? host : '[::1]'}:${this.port}`);
    },
    async getBrowserLaunchHostname({ useIPv6, useIPv4 }) {
        if (this.browserLaunchHostname !== 'auto') return this.browserLaunchHostname;
        if (useIPv6 && useIPv4 && !this.browserLaunchAvoidLocalhost) return 'localhost';
        if (useIPv6) return '[::1]';
        return useIPv4 ? '127.0.0.1' : this.browserLaunchHostname;
    },
    getBrowserLaunchUrl(hostname) {
        const port = this.browserLaunchPort >= 0 ? this.browserLaunchPort : this.port;
        return new URL(`${this.ssl ? 'https' : 'http'}://${hostname}:${port}`);
    },
};
forwardRouteRejections();
const app = express();
app.disable('x-powered-by');
const prefix = 'x-sillytavern-plugin-host-';
function decode(value) {
    return JSON.parse(Buffer.from(value, 'base64').toString());
}

app.use((req, res, next) => {
    if (req.headers[prefix + 'token'] !== init.token) {
        return res.sendStatus(403);
    }
    const profile = decode(req.headers[prefix + 'profile']);
    const directories = {};
    for (const [key, subdir] of Object.entries(USER_DIRECTORY_TEMPLATE)) {
        directories[key] = path.join(init.dataRoot, profile.handle, subdir);
    }
    req.user = { profile, directories };
    const session = req.headers[prefix + 'session'];
    req.session = decode(session);
    onHeaders(res, () => {
        const updated = Buffer.from(JSON.stringify(req.session ?? null)).toString('base64');
        if (updated !== session) {
            res.setHeader(prefix + 'session', updated);
        }
    });
    const peer = req.headers[prefix + 'peer'];
    if (peer) {
        const address = peer.slice(0, peer.lastIndexOf(':')).replace(/^\[|\]$/g, '');
        Object.defineProperty(req.socket, 'remoteAddress', { value: address, configurable: true });
    }
    if (req.headers[prefix + 'secure'] === 'true') {
        Object.defineProperty(req, 'protocol', { value: 'https' });
    }
    for (const key of Object.keys(req.headers)) {
        if (key.startsWith(prefix)) delete req.headers[key];
    }
    for (let i = req.rawHeaders.length - 2; i >= 0; i -= 2) {
        if (req.rawHeaders[i].toLowerCase().startsWith(prefix)) req.rawHeaders.splice(i, 2);
    }
    next();
});
app.use(express.json({ limit: '500mb' }));
app.use(express.urlencoded({ extended: true, limit: '500mb' }));
app.use(multer({ dest: path.join(init.dataRoot, UPLOADS_DIRECTORY), limits: { fieldSize: 500 * 1024 * 1024 } }).single('avatar'));
app.use((req, res, next) => {
    if (req.file) {
        req.file.originalname = Buffer.from(req.file.originalname, 'latin1').toString('utf8');
        const upload = req.file.path;
        res.once('close', () => fs.promises.rm(upload, { force: true }).catch(console.warn));
    }
    next();
});

const loaded = new Set();
const exitHooks = [];
for (const candidates of init.plugins) {
    for (const file of candidates) {
        try {
            const plugin = await import(pathToFileURL(file).href);
            const info = plugin.info ?? plugin.default?.info;
            const start = plugin.init ?? plugin.default?.init;
            const exit = plugin.exit ?? plugin.default?.exit;
            if (!['id', 'name', 'description'].every(field => typeof info?.[field] === 'string') || typeof start !== 'function') {
                throw new Error('Missing plugin info or init function');
            }
            if (!/^[a-z0-9_-]+$/.test(info.id) || loaded.has(info.id)) {
                throw new Error(`Invalid or duplicate plugin ID: ${info.id}`);
            }
            const router = express.Router();
            await start(router);
            loaded.add(info.id);
            if (router.stack.length) app.use(`/api/plugins/${info.id}`, router);
            if (typeof exit === 'function') exitHooks.push(exit);
            break;
        } catch (error) {
            console.error(`Failed to load plugin from ${file}:`, error);
        }
    }
}
const notFound = path.join(init.dataRoot, '_errors/url-not-found.html');
app.use((_req, res) => res.status(404).send(fs.existsSync(notFound) ? fs.readFileSync(notFound, 'utf8') : ''));
app.use(routeErrorMiddleware);
const server = app.listen(0, '127.0.0.1');
await once(server, 'listening');
process.stdout.write(`\nSILLYTAVERN_PLUGINS_READY=${server.address().port}\n`);
for await (const line of messages) {
    const message = JSON.parse(line);
    if (message.event === EVENT_NAMES.SERVER_STARTED) {
        serverEvents.emit(EVENT_NAMES.SERVER_STARTED, { url: new URL(message.url) });
    }
}
server.close();
await Promise.all(exitHooks.map(exit => exit()));
process.exit(0);
