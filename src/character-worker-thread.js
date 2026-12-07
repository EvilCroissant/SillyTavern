import { parentPort } from 'node:worker_threads';

import { parse } from './character-card-parser.js';
import { calculateDataSize, getCharaCardV2, toShallow } from './character-projection.js';

parentPort.on('message', async ({ file, item, directories, ctimeMs }) => {
    try {
        const source = JSON.parse(await parse(file));
        const hadChatName = source?.chat != null;
        const character = getCharaCardV2(source, directories, false);
        character.avatar = item;
        character.date_added = ctimeMs;
        character.create_date ||= new Date(Math.round(ctimeMs)).toISOString();
        character.data_size = calculateDataSize(character.data);
        parentPort.postMessage({ summary: toShallow(character), hadChatName });
    } catch (error) {
        parentPort.postMessage({ error });
    }
});
