# The editor for text files

`codemirror.min.js` is [CodeMirror 6](https://codemirror.net) with the languages and the glue
of `entry.js`, in one file. CodeMirror, its languages, Lezer and the small packages they need are
all under the MIT licence in `LICENSE`. The page loads the file when somebody begins to edit.

To build it again, in a folder outside the repository:

    mkdir /tmp/editor && cp entry.js package.json package-lock.json /tmp/editor && cd /tmp/editor
    npm ci
    npm run build
    cp codemirror.min.js <repository>/crates/ui/vendor/codemirror/

`package.json` and `package-lock.json` name the exact version of everything. For newer ones, change
them in `package.json`, run `npm install` and copy both files back as well.
