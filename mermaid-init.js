// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Kiseki docs mermaid theme.
//
// Uses mermaid's `base` theme plus explicit themeVariables rather than the
// stock `default`/`dark` pair, so diagrams sit on mdBook's navy palette
// instead of shipping white boxes onto a dark page.
//
// DIAGRAM COLOUR LANGUAGE — keep this consistent across every figure so a
// reader learns it once. Apply with `classDef` + `class` in the diagram (see
// docs/operations/durability.md for a worked example):
//
//   data     teal    chunks, fragments, the bytes being stored
//   meta     amber   delta log, compositions, the ordering spine
//   control  violet  control plane, admin, out-of-band operations
//   crypto   rose    keys, envelopes, the security boundary
//   fabric   slate   transport and infrastructure (recedes deliberately)
//
// Flat fills, 1px strokes, no shadows or gradients — matches navy's restraint
// and keeps the SVG legible when scaled down.

(() => {
    const darkThemes = ['ayu', 'navy', 'coal'];
    const lightThemes = ['light', 'rust'];

    const classList = document.getElementsByTagName('html')[0].classList;

    let lastThemeWasLight = true;
    for (const cssClass of classList) {
        if (darkThemes.includes(cssClass)) {
            lastThemeWasLight = false;
            break;
        }
    }

    // Shared across both schemes: the domain hues. Fills are tinted per scheme
    // (see below) but the hue identity never changes, so "teal means data"
    // holds whichever theme the reader picks.
    const dark = {
        background: 'transparent',
        primaryColor: '#1f2433',
        primaryTextColor: '#c8cad8',
        primaryBorderColor: '#4a5268',
        lineColor: '#6b7a90',
        textColor: '#bcbdd0',
        mainBkg: '#1f2433',
        nodeBorder: '#4a5268',
        clusterBkg: '#191d29',
        clusterBorder: '#343c50',
        edgeLabelBackground: '#161923',
        tertiaryColor: '#191d29',
        // sequence / state extras
        actorBkg: '#1f2433',
        actorBorder: '#4a5268',
        actorTextColor: '#c8cad8',
        labelBoxBkgColor: '#1f2433',
        labelBoxBorderColor: '#4a5268',
        noteBkgColor: '#2a2f40',
        noteTextColor: '#c8cad8',
        noteBorderColor: '#4a5268',
    };

    const light = {
        background: 'transparent',
        primaryColor: '#f4f5f8',
        primaryTextColor: '#2b2f3a',
        primaryBorderColor: '#b9bfcd',
        lineColor: '#7b8699',
        textColor: '#2b2f3a',
        mainBkg: '#f4f5f8',
        nodeBorder: '#b9bfcd',
        clusterBkg: '#eceef3',
        clusterBorder: '#c9cfdb',
        edgeLabelBackground: '#ffffff',
        tertiaryColor: '#eceef3',
        actorBkg: '#f4f5f8',
        actorBorder: '#b9bfcd',
        actorTextColor: '#2b2f3a',
        labelBoxBkgColor: '#f4f5f8',
        labelBoxBorderColor: '#b9bfcd',
        noteBkgColor: '#e7eaf1',
        noteTextColor: '#2b2f3a',
        noteBorderColor: '#b9bfcd',
    };

    mermaid.initialize({
        startOnLoad: true,
        theme: 'base',
        themeVariables: lastThemeWasLight ? light : dark,
        flowchart: { curve: 'basis', htmlLabels: true, padding: 12 },
        sequence: { useMaxWidth: true, mirrorActors: false, boxMargin: 8 },
        fontFamily:
            '-apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif',
    });

    // Re-render on theme switch by reloading — mermaid has already rasterised
    // the SVG with the old variables by this point.
    for (const darkTheme of darkThemes) {
        const el = document.getElementById('mdbook-theme-' + darkTheme);
        if (el) {
            el.addEventListener('click', () => {
                if (lastThemeWasLight) {
                    window.location.reload();
                }
            });
        }
    }

    for (const lightTheme of lightThemes) {
        const el = document.getElementById('mdbook-theme-' + lightTheme);
        if (el) {
            el.addEventListener('click', () => {
                if (!lastThemeWasLight) {
                    window.location.reload();
                }
            });
        }
    }
})();
