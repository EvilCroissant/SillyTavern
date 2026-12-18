const fs = require('node:fs');
const path = require('node:path');
const revision = fs.readFileSync(path.join(__dirname, 'revision'), 'utf8');
let url;
process.serverEvents.on('server-started', event => { url = event.url.href; });

exports.info = { id: 'fixture', name: 'Fixture', description: 'Exercise the existing plugin API' };
exports.init = async function (router) {
    console.log('Initializing fixture');
    router.post('/echo/:word', (req, res) => {
        req.session.marker = 'written';
        res.set('X-SillyTavern-Plugin-Host-Internal', 'private').status(201).json({
            revision, url, body: req.body, word: req.params.word, query: req.query,
            base: req.baseUrl, handle: req.user.profile.handle,
            chats: path.basename(req.user.directories.chats),
            extra: req.get('X-SillyTavern-Plugin-Host-Extra'),
        });
    });
    router.get('/rejected', async () => { throw new Error('fixture rejection'); });
    router.get('/session', (req, res) => res.json({ marker: req.session.marker }));
    router.get('/redirect', (_req, res) => res.redirect(307, '/login'));
    router.get('/events', (_req, res) => {
        res.type('text/event-stream').write('data: first\n\n');
        const timer = setInterval(() => {
            if (fs.existsSync(path.join(__dirname, 'continue'))) {
                clearInterval(timer);
                res.end('data: second\n\n');
            }
        }, 10);
        res.on('close', () => clearInterval(timer));
    });
};
exports.exit = async function () {
    fs.writeFileSync(path.join(__dirname, 'stopped'), 'fixture');
};
