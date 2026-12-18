// Optional maintenance build for the checked-in browser libraries.
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import webpack from 'webpack';

const root = fileURLToPath(new URL('.', import.meta.url));
webpack({
    mode: 'production',
    entry: path.join(root, 'public/lib.js'),
    devtool: false,
    experiments: { outputModule: true },
    performance: { hints: false },
    output: {
        path: path.join(root, 'rust/vendor/frontend'),
        filename: 'lib.js',
        libraryTarget: 'module',
    },
}, (error, stats) => {
    if (error || stats.hasErrors()) {
        console.error(error ?? stats.toString({ all: false, errors: true }));
        process.exitCode = 1;
    }
});
