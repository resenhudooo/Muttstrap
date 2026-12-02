# Third-party notices

Muttstrap incorporates design patterns, compatibility schemas, and behaviours adapted from the following open-source projects, all used under their respective licenses.

---

## Masterstrap (MIT License)

Parts of Muttstrap's behaviour (settings schema, FastFlag handling, Roblox install/launch pipeline, protocol handling, UI layout, and free public presets) are ported from Masterstrap's public source, released under the MIT License:

```text
MIT License

Copyright (c) 2026 Masterstrap

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## Bloxstrap (MIT License)

Muttstrap implements compatibility with the `BloxstrapRPC` activity log protocol, Roblox deployment CDN handling, mod overlay concepts, and Bloxstrap configuration import formats, and bundles Bloxstrap's mod resources (`OldAvatarBackground.rbxl`, `OldWalk.mp3`, `OldJump.mp3`, `OldGetUp.mp3`, `Empty.mp3`), inspired by [Bloxstrap](https://github.com/bloxstraplabs/bloxstrap) (MIT License):

```text
MIT License

Copyright (c) 2022 pizzaboxer

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## ExploitStrap (MIT License)

Muttstrap's atomic Park-and-Rename version profile isolation, crash analysis rules, and ExploitStrap (`MrExStrap`) configuration importer compatibility draw from [ExploitStrap](https://github.com/ExploitStrap/ExploitStrap) (MIT License):

```text
MIT License

Copyright (c) ExploitStrap Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## robloxmanager (MIT License)

Muttstrap's multi-account DPAPI storage patterns, Cross-Device Login flow, and per-launch `-multiinstance` / `-versionprofile` account launching draw inspiration from `robloxmanager` (MIT License):

```text
MIT License

Copyright (c) robloxmanager Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## Slint

The UI toolkit is [Slint](https://slint.dev), used under the Slint Royalty-free Desktop, Mobile, and
Web Applications License. That license requires visible attribution to Slint (for example the
`AboutSlint` widget or a "Made with Slint" badge on the About page or the project website).
Muttstrap shows Slint's `AboutSlint` widget at the bottom of About > Credits (`ui/pages/about.slint`);
keep it, or an equivalent visible credit, in forks. Current terms:
https://slint.dev/terms-and-conditions
