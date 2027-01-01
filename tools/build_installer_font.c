/* Host-side FreeType atlas generator. SPDX-License-Identifier: Apache-2.0 */
#include <stdio.h>
#include <stdlib.h>
#include <locale.h>
#include <wchar.h>
#include <ft2build.h>
#include FT_FREETYPE_H
#include FT_SYNTHESIS_H

int main(int argc, char **argv) {
    FT_Library lib;
    FT_Face faces[2];
    if (argc != 5 || !setlocale(LC_CTYPE, "C.UTF-8") || FT_Init_FreeType(&lib) ||
        FT_New_Face(lib, argv[1], strtol(argv[2], NULL, 10), &faces[0]) ||
        FT_New_Face(lib, argv[1], strtol(argv[2], NULL, 10), &faces[1])) return 1;
    FILE *out = fopen(argv[4], "wb"), *source = fopen(argv[3], "r");
    if (!out || !source) return 1;
    static unsigned char wanted[65536];
    for (int i = 32; i < 127; i++) wanted[i] = 1;
    wint_t c;
    while ((c = fgetwc(source)) != WEOF) if (c >= 127 && c < sizeof(wanted)) wanted[c] = 1;
    if (ferror(source)) return 1;
    fclose(source);
    const unsigned sizes[] = {15, 26, 16};
    for (int style = 0; style < 3; style++) {
        FT_Face face = faces[style != 0];
        if (FT_Set_Pixel_Sizes(face, 0, sizes[style])) return 1;
        for (unsigned ch = 32; ch < sizeof(wanted); ch++) {
            if (!wanted[ch]) continue;
            if (!FT_Get_Char_Index(face, ch) || FT_Load_Char(face, ch, FT_LOAD_RENDER)) return 1;
            FT_GlyphSlot g = face->glyph;
            if (style == 2) FT_GlyphSlot_Embolden(g);
            FT_Bitmap *b = &g->bitmap;
            unsigned char record[5 + 40 * 40] = {
                g->advance.x >> 6, b->width, b->rows, g->bitmap_left, g->bitmap_top,
            };
            if (b->width > 40 || b->rows > 40 || b->pitch < 0) return 1;
            for (unsigned y = 0; y < b->rows; y++)
                for (unsigned x = 0; x < b->width; x++) record[5 + y * 40 + x] = b->buffer[y * b->pitch + x];
            unsigned char key[] = {ch, ch >> 8, style};
            if (fwrite(key, sizeof(key), 1, out) != 1 || fwrite(record, sizeof(record), 1, out) != 1) return 1;
        }
    }
    FT_Done_FreeType(lib);
    return fclose(out) != 0;
}
