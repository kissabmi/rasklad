import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const extPath = path.join(__dirname, 'rasklad@kissabmi.github.io', 'extension.js');

function loadExtensionClass({ modalCount = 0, focusActor = null, sources = {}, currentSource = null, focusWindow = null } = {}) {
    class Extension {}
    class Actor {
        constructor(parent = null) {
            this._parent = parent;
        }
        get_parent() {
            return this._parent;
        }
    }
    class StEntry extends Actor {}
    class StPasswordEntry extends StEntry {}
    class ClutterText extends Actor {
        constructor(parent = null, passwordChar = '\0', { asMethod = false } = {}) {
            super(parent);
            if (asMethod) {
                this._pwdChar = passwordChar;
                this.get_password_char = () => this._pwdChar;
            } else {
                this.password_char = passwordChar;
            }
        }
    }

    const Main = { modalCount };
    const St = { Entry: StEntry, PasswordEntry: StPasswordEntry };
    const Keyboard = {
        getInputSourceManager: () => ({ inputSources: sources, currentSource }),
    };
    const Gio = {
        DBus: { session: {} },
        BusNameOwnerFlags: { NONE: 0 },
        DBusExportedObject: { wrapJSObject: () => ({ export() {}, unexport() {} }) },
        bus_own_name_on_connection: () => 1,
        bus_unown_name: () => {},
    };
    const GLib = {};
    const globalObj = {
        stage: { get_key_focus: () => focusActor },
        display: { focus_window: focusWindow },
    };

    // Strip GJS ESM imports and expose default export class inside a sandboxed VM context.
    const raw = fs.readFileSync(extPath, 'utf8');
    const transformed = raw
        .replace(/^import\s+.*?;$/gm, '')
        .replace(/export\s+default\s+class\s+RaskladBridgeExtension\b/, 'class RaskladBridgeExtension')
        + '\nRaskladBridgeExtension;\n';

    const ctx = vm.createContext({
        Gio,
        GLib,
        St,
        Extension,
        Keyboard,
        Main,
        global: globalObj,
    });
    const Cls = vm.runInContext(transformed, ctx, { filename: extPath });
    return {
        ext: new Cls(),
        Main,
        globalObj,
        classes: { Actor, StEntry, StPasswordEntry, ClutterText },
    };
}

test('modalCount > 0 returns true even when global.stage.get_key_focus() is null', () => {
    const { ext } = loadExtensionClass({ modalCount: 1, focusActor: null });
    assert.equal(ext._isShellPasswordFocused(), true);
    const [, , , , isPassword] = ext.GetState();
    assert.equal(isPassword, true);
});

test('null focus with modalCount === 0 returns false', () => {
    const { ext } = loadExtensionClass({ modalCount: 0, focusActor: null });
    assert.equal(ext._isShellPasswordFocused(), false);
});

test('Clutter.Text child inside St.PasswordEntry is detected via ancestor walk even with empty password_char', () => {
    const env = loadExtensionClass({ modalCount: 0 });
    const { StPasswordEntry, ClutterText, Actor } = env.classes;
    const pwdEntry = new StPasswordEntry(null);
    const innerText = new ClutterText(pwdEntry, '\0');
    env.globalObj.stage.get_key_focus = () => innerText;
    assert.equal(env.ext._isShellPasswordFocused(), true);

    // Deeper descendant inside St.PasswordEntry is also detected.
    const wrapper = new Actor(pwdEntry);
    const nested = new ClutterText(wrapper, 0);
    env.globalObj.stage.get_key_focus = () => nested;
    assert.equal(env.ext._isShellPasswordFocused(), true);
});

test('standalone Clutter.Text with non-zero password_char (string, codepoint, or getter) is detected', () => {
    const env = loadExtensionClass({ modalCount: 0 });
    const { StEntry, ClutterText } = env.classes;
    const normalParent = new StEntry(null);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalParent, '•');
    assert.equal(env.ext._isShellPasswordFocused(), true);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalParent, 0x25cf);
    assert.equal(env.ext._isShellPasswordFocused(), true);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalParent, '•', { asMethod: true });
    assert.equal(env.ext._isShellPasswordFocused(), true);
});

test('regular Clutter.Text inside St.Entry with NUL or 0 password_char is not flagged as password', () => {
    const env = loadExtensionClass({ modalCount: 0 });
    const { StEntry, ClutterText } = env.classes;
    const normalEntry = new StEntry(null);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalEntry, '\0');
    assert.equal(env.ext._isShellPasswordFocused(), false);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalEntry, 0, { asMethod: true });
    assert.equal(env.ext._isShellPasswordFocused(), false);

    env.globalObj.stage.get_key_focus = () => new ClutterText(normalEntry, '');
    assert.equal(env.ext._isShellPasswordFocused(), false);
});
