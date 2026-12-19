/*
 * The libjpeg API lets a single-pass encoder supply its own quantization
 * tables. Keep its error handling here: no longjmp may cross a Rust frame.
 * One compressor per coding lane, used by one thread at a time.
 */
#include <setjmp.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <jpeglib.h>

/* Private kernel ABI of the pinned, statically linked libjpeg-turbo. The
 * 8-bit SIMD build uses 16-bit DCT coefficients and multipliers. Keep the
 * ordinary raw-data path for processors without the matching kernels. */
#if LIBJPEG_TURBO_VERSION_NUMBER != 3001000 || !defined(WITH_SIMD)
#error "Recheck the planar JPEG kernels against libjpeg-turbo's jsimddct.h"
#endif
extern int jsimd_can_idct_islow(void);
extern void jsimd_idct_islow(j_decompress_ptr, jpeg_component_info *, JCOEFPTR,
                             JSAMPARRAY, JDIMENSION);
extern int jsimd_can_fdct_islow(void);
extern int jsimd_can_quantize(void);

int teleport_planar_simd(void)
{
    return jsimd_can_fdct_islow() && jsimd_can_quantize();
}

/* Rust reads only these copies, never the compressor's or decoder's private
 * state. Clear the unused suffix: libjpeg need not have initialized it. */
struct huffman {
    unsigned char counts[16];
    unsigned char values[256];
};

static int copy_codes(struct huffman out[4], JHUFF_TBL *const *dc, JHUFF_TBL *const *ac)
{
    for (unsigned i = 0; i < 4; i++) {
        const JHUFF_TBL *h = (i < 2 ? dc : ac)[i & 1];
        if (!h)
            return 0;
        size_t used = 0;
        for (unsigned k = 1; k <= 16; k++)
            used += h->bits[k];
        if (used > 256)
            return 0;
        memcpy(out[i].counts, h->bits + 1, 16);
        memcpy(out[i].values, h->huffval, used);
        memset(out[i].values + used, 0, 256 - used);
    }
    return 1;
}

struct encoder {
    struct jpeg_compress_struct jpeg;
    struct jpeg_error_mgr error;
    struct jpeg_destination_mgr dest;
    jmp_buf bailout;
    JHUFF_TBL standard_ac;
    int quality;
};

static void fail(j_common_ptr jpeg)
{
    /* jpeg is the first member of encoder. */
    longjmp(((struct encoder *)jpeg)->bailout, 1);
}

static void noop(j_compress_ptr jpeg) { (void)jpeg; }

/* Rust supplies a fixed buffer. Never grow it or suspend the writer. */
static boolean full(j_compress_ptr jpeg)
{
    fail((j_common_ptr)jpeg);
    return FALSE;
}

void teleport_420_free(struct encoder *enc)
{
    jpeg_destroy_compress(&enc->jpeg);
    free(enc);
}

struct encoder *teleport_420_new(void)
{
    /* Keep the allocation reachable on the longjmp cleanup path. */
    struct encoder *volatile enc = calloc(1, sizeof(*enc));
    if (!enc)
        return NULL;
    enc->jpeg.err = jpeg_std_error(&enc->error);
    enc->error.error_exit = fail;
    if (setjmp(enc->bailout)) {
        teleport_420_free(enc);
        return NULL;
    }
    jpeg_create_compress(&enc->jpeg);
    enc->jpeg.input_components = 3;
    enc->jpeg.in_color_space = JCS_YCbCr;
    jpeg_set_defaults(&enc->jpeg);
    /* Default to 4:2:0; updated per call in teleport_planar_encode. */
    for (int p = 0; p < 3; p++) {
        jpeg_component_info *component = &enc->jpeg.comp_info[p];
        component->h_samp_factor = component->v_samp_factor = p == 0 ? 2 : 1;
    }
    enc->standard_ac = *enc->jpeg.ac_huff_tbl_ptrs[0];
    enc->jpeg.raw_data_in = TRUE;
    enc->jpeg.dest = &enc->dest;
    enc->dest.init_destination = noop;
    enc->dest.term_destination = noop;
    enc->dest.empty_output_buffer = full;
    return enc;
}

/* A fixed luminance AC table keeps the encoder single-pass. The code
 * lengths come from pooled run/size histograms of moving textures,
 * test cards, photos and graphics at qualities 85-95. Include all 162
 * baseline symbols so rare runs and sizes remain encodable. */
static const JHUFF_TBL screen_ac = {
    {0, 0, 1, 3, 2, 4, 2, 4, 8, 6, 9, 12, 7, 8, 12, 11, 73},
    {
        0x01, 0x02, 0x03, 0x11, 0x00, 0x04, 0x21, 0x05, 0x12, 0x31, 0x41, 0x06,
        0x51, 0x13, 0x22, 0x61, 0xf0, 0x14, 0x71, 0x07, 0x91, 0x81, 0x15, 0x32,
        0xa1, 0x16, 0x23, 0x42, 0xb1, 0xe1, 0x33, 0xc1, 0x08, 0x66, 0x62, 0xd1,
        0xa5, 0x36, 0xf1, 0x84, 0x65, 0x92, 0xe4, 0x52, 0x18, 0x82, 0x24, 0x19,
        0x85, 0xe3, 0x63, 0x43, 0x09, 0x67, 0x35, 0x17, 0x72, 0x25, 0x37, 0x34,
        0xe5, 0xa6, 0x1a, 0x53, 0x44, 0xa2, 0xa3, 0xb4, 0x83, 0x64, 0x73, 0xc4,
        0x54, 0xd2, 0xa4, 0xc3, 0xb2, 0x93, 0xb3, 0x75, 0x38, 0x45, 0x74, 0x0a,
        0xc2, 0xb5, 0xd3, 0xe2, 0x26, 0x94, 0x46, 0x76, 0x55, 0x39, 0x86, 0xc5,
        0x27, 0x47, 0x95, 0x56, 0xd4, 0xb6, 0x28, 0xd5, 0x68, 0x48, 0x96, 0xc6,
        0x57, 0xf2, 0xd6, 0x29, 0x87, 0xf5, 0xf3, 0x97, 0x58, 0xc7, 0xd7, 0x2a,
        0x77, 0x3a, 0x49, 0x4a, 0x59, 0x5a, 0x69, 0x6a, 0x78, 0x79, 0x7a, 0x88,
        0x89, 0x8a, 0x98, 0x99, 0x9a, 0xa7, 0xa8, 0xa9, 0xaa, 0xb7, 0xb8, 0xb9,
        0xba, 0xc8, 0xc9, 0xca, 0xd8, 0xd9, 0xda, 0xe6, 0xe7, 0xe8, 0xe9, 0xea,
        0xf4, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    },
    FALSE
};

/* One step per diagonal (row + column in an 8x8 block). A zero keeps
 * libjpeg's step for that coefficient: DC on both planes and the first
 * two AC bands on luma. The SIMD writer uses finer steps for detail and
 * colour edges, with a larger rounding threshold for faint AC energy
 * (transform.rs). The ordinary encoder uses the original, wider steps.
 * Interpolate from the standard steps at 75. Above 90 the luma steps blend
 * back towards the original curve. The chroma steps meet it directly.
 * Neither transition coarsens any step. */
static void set_quality(struct encoder *enc, int quality)
{
    static const unsigned detail[2][15] = {
        {0,  0,  0, 21, 30, 36, 47, 61, 72, 78, 79, 80, 80, 80, 80},
        {0, 16, 21, 27, 38, 46, 46, 46, 46, 46, 46, 46, 46, 46, 46}
    };
    static const unsigned fine[2][15] = {
        {0,  0,  0, 21, 26, 31, 40, 45, 50, 55, 65, 65, 65, 65, 65},
        {0, 16, 21, 21, 30, 35, 38, 38, 38, 38, 38, 38, 38, 38, 38}
    };
    struct jpeg_compress_struct *jpeg = &enc->jpeg;
    enc->quality = quality;
    /* At very high quality long zero runs are much less common. */
    *jpeg->ac_huff_tbl_ptrs[0] =
        quality > 75 && quality <= 95 ? screen_ac : enc->standard_ac;
    /* Preserve the original settings at both ends of the slider. */
    if (quality <= 75 || quality >= 99) {
        jpeg_set_quality(jpeg, quality, TRUE);
        return;
    }

    /* Quality 50 gives the unscaled tables. Above 50 libjpeg scales a
     * step by (100 - quality) / 50 and rounds to the nearest integer. */
    jpeg_set_quality(jpeg, 50, TRUE);
    int tune = quality <= 95 && teleport_planar_simd();
    for (unsigned p = 0; p < 2; p++) {
        UINT16 *steps = jpeg->quant_tbl_ptrs[p]->quantval;
        for (unsigned i = 0; i < 64; i++) {
            unsigned band = i / 8 + i % 8;
            unsigned target = tune ? fine[p][band] : detail[p][band];
            unsigned step;
            if (!target) {
                step = (steps[i] * (100 - quality) + 25) / 50;
            } else if (quality < 90) {
                unsigned at75 = (steps[i] + 1) / 2;
                unsigned at90 = (target + 2) / 5;
                step = (at75 * (90 - quality) + at90 * (quality - 75) + 7) / 15;
            } else if (tune && p == 0) {
                unsigned mix = target * (97 - quality) + detail[p][band] * (quality - 90);
                step = (mix * (100 - quality) + 175) / 350;
            } else {
                step = (target * (100 - quality) + 25) / 50;
            }
            steps[i] = (UINT16)(step ? step : 1);
        }
    }
}

/* Width is a whole number of MCUs (16 px for 4:2:0/4:2:2, 8 px for 4:4:4).
 * The final row group may be short: repeat each plane's own last row. */
size_t teleport_planar_encode(struct encoder *enc, unsigned width, unsigned height,
                              int h_samp, int v_samp,
                              const unsigned char *const planes[3], const size_t strides[3],
                              int quality, unsigned char *output, size_t capacity)
{
    struct jpeg_compress_struct *jpeg = &enc->jpeg;
    if (setjmp(enc->bailout))
        return 0; /* Rust discards this compressor on error. */

    if ((h_samp != 1 && h_samp != 2) || (v_samp != 1 && v_samp != 2) ||
        (h_samp == 1 && v_samp == 2))
        return 0;

    jpeg->image_width = width;
    jpeg->image_height = height;
    jpeg->comp_info[0].h_samp_factor = h_samp;
    jpeg->comp_info[0].v_samp_factor = v_samp;
    jpeg->comp_info[1].h_samp_factor = 1;
    jpeg->comp_info[1].v_samp_factor = 1;
    jpeg->comp_info[2].h_samp_factor = 1;
    jpeg->comp_info[2].v_samp_factor = 1;
    if (enc->quality != quality)
        set_quality(enc, quality);
    enc->dest.next_output_byte = output;
    enc->dest.free_in_buffer = capacity;
    jpeg_start_compress(jpeg, TRUE);
    unsigned mcu_h = (unsigned)v_samp * 8;
    for (unsigned y = 0; y < height; y += mcu_h) {
        JSAMPROW rows[3][16];
        JSAMPARRAY group[3] = {rows[0], rows[1], rows[2]};
        for (unsigned p = 0; p < 3; p++) {
            unsigned down = p == 0 ? 1 : (unsigned)v_samp;
            unsigned comp_rows = mcu_h / down;
            unsigned last = (height - 1) / down;
            for (unsigned r = 0; r < comp_rows; r++) {
                unsigned row = y / down + r;
                /* jpeg_write_raw_data reads these rows, its API predates const. */
                rows[p][r] = (JSAMPROW)(planes[p] + strides[p] * (row < last ? row : last));
            }
        }
        if (jpeg_write_raw_data(jpeg, group, mcu_h) != mcu_h)
            return 0;
    }
    jpeg_finish_compress(jpeg);
    return capacity - enc->dest.free_in_buffer;
}

/* Ask libjpeg to write the header for this quality and sampling. The fast
 * writer reuses it, patching just the dimensions for each run. Its scan
 * must use exactly the tables described by that header. */
size_t teleport_planar_template(struct encoder *enc, int h_samp, int v_samp, int quality,
                                unsigned char *output, size_t capacity,
                                UINT16 steps[2][64], struct huffman codes[4])
{
    static const unsigned char black[16 * 16] = {0};
    const unsigned char *planes[3] = {black, black, black};
    const size_t strides[3] = {16, 16, 16};
    size_t len = teleport_planar_encode(enc, 16, 16, h_samp, v_samp, planes, strides,
                                        quality, output, capacity);
    if (!len || !copy_codes(codes, enc->jpeg.dc_huff_tbl_ptrs, enc->jpeg.ac_huff_tbl_ptrs))
        return 0;
    for (unsigned i = 0; i < 2; i++)
        memcpy(steps[i], enc->jpeg.quant_tbl_ptrs[i]->quantval, 64 * sizeof(UINT16));
    return len;
}

/*
 * Direct raw planar strip decoder. Feeds a small header (full header on table
 * change, or [SOI, SOF0, SOS] when DQT/DHT are already loaded in `jpeg`) plus
 * the borrowed strip and a static EOI through a segmented jpeg_source_mgr.
 * The scan reader can unstuff the bytes into scratch without changing the
 * libjpeg source, so a fallback needs neither a rewind nor a second header.
 */
static const unsigned char TELEPORT_EOI[2] = {0xFF, 0xD9};

struct mem2_src {
    struct jpeg_source_mgr pub;
    const unsigned char *seg1;
    size_t seg1_len;
    int stage; /* 0 = header, 1 = entropy, 2 = EOI, 3 = exhausted */
};

struct decoder {
    struct jpeg_decompress_struct jpeg;
    struct jpeg_error_mgr error;
    struct mem2_src src;
    jmp_buf bailout;
    unsigned char *discard_row;
    size_t discard_cap;
};

static void dec_fail(j_common_ptr jpeg)
{
    /* jpeg is the first member of decoder. */
    longjmp(((struct decoder *)jpeg)->bailout, 1);
}

static void dec_quiet_msg(j_common_ptr jpeg) { (void)jpeg; }
static void src_noop(j_decompress_ptr jpeg) { (void)jpeg; }

static boolean src_fill(j_decompress_ptr jpeg)
{
    struct mem2_src *src = (struct mem2_src *)jpeg->src;
    if (src->stage == 0) {
        src->stage = 1;
        if (src->seg1_len > 0) {
            src->pub.next_input_byte = src->seg1;
            src->pub.bytes_in_buffer = src->seg1_len;
            return TRUE;
        }
    }
    if (src->stage == 1) {
        src->stage = 2;
        src->pub.next_input_byte = TELEPORT_EOI;
        src->pub.bytes_in_buffer = sizeof(TELEPORT_EOI);
        return TRUE;
    }
    src->stage = 3;
    src->pub.next_input_byte = TELEPORT_EOI;
    src->pub.bytes_in_buffer = sizeof(TELEPORT_EOI);
    return TRUE;
}

static void src_skip(j_decompress_ptr jpeg, long num_bytes)
{
    struct mem2_src *src = (struct mem2_src *)jpeg->src;
    if (num_bytes <= 0)
        return;
    size_t skip = (size_t)num_bytes;
    while (skip > src->pub.bytes_in_buffer) {
        skip -= src->pub.bytes_in_buffer;
        src_fill(jpeg);
        if (src->stage == 3) {
            src->pub.bytes_in_buffer = 0;
            return;
        }
    }
    src->pub.next_input_byte += skip;
    src->pub.bytes_in_buffer -= skip;
}

void teleport_planar_decoder_free(struct decoder *dec)
{
    if (!dec)
        return;
    jpeg_destroy_decompress(&dec->jpeg);
    free(dec->discard_row);
    free(dec);
}

struct decoder *teleport_planar_decoder_new(void)
{
    struct decoder *volatile dec = calloc(1, sizeof(*dec));
    if (!dec)
        return NULL;
    dec->jpeg.err = jpeg_std_error(&dec->error);
    dec->error.error_exit = dec_fail;
    dec->error.output_message = dec_quiet_msg;
    if (setjmp(dec->bailout)) {
        teleport_planar_decoder_free(dec);
        return NULL;
    }
    jpeg_create_decompress(&dec->jpeg);
    dec->src.pub.init_source = src_noop;
    dec->src.pub.fill_input_buffer = src_fill;
    dec->src.pub.skip_input_data = src_skip;
    dec->src.pub.resync_to_restart = jpeg_resync_to_restart;
    dec->src.pub.term_source = src_noop;
    dec->jpeg.src = &dec->src.pub;
    return dec;
}

/* One batch of MCUs in scan order, owned by the Rust reader until the next call.
 * The callback does no libjpeg work: a longjmp can never cross it. */
typedef JBLOCKROW (*read_blocks_fn)(void *, const struct huffman *, unsigned, unsigned, int);

/* Both decoders use the very same checked destination rows. Pixels beyond
 * the bottom of the last group go to a full-width scratch row. */
static void output_rows(struct decoder *dec, JSAMPIMAGE group, unsigned y,
                        unsigned char *const planes[3], const size_t strides[3],
                        const size_t rows[3])
{
    for (int c = 0; c < dec->jpeg.num_components; c++) {
        unsigned count = dec->jpeg.comp_info[c].v_samp_factor * DCTSIZE;
        for (unsigned r = 0; r < count; r++) {
            size_t row = y * count + r;
            group[c][r] = row < rows[c] ? planes[c] + row * strides[c] : dec->discard_row;
        }
    }
}

static void write_block(j_decompress_ptr j, jpeg_component_info *component,
                        JCOEFPTR co, JSAMPARRAY lines, unsigned x)
{
    /* The reader marks DC-only blocks with a value that cannot be a
     * baseline AC coefficient. ISLOW rounds the constant sample after
     * dividing by eight. Leave saturation to the kernel outside [0,255]. */
    if (co[1] == -32768) {
        int dc = co[0] * component->quant_table->quantval[0];
        if (dc >= -1024 && dc <= 1019) {
            for (int r = 0; r < 8; r++)
                memset(lines[r] + x, (dc + 1028) / 8, 8);
            return;
        }
        co[1] = 0;
    }
    jsimd_idct_islow(j, component, co, lines, x);
}

static int read_scan(struct decoder *dec, void *reader, read_blocks_fn read_blocks,
                     JSAMPIMAGE group, unsigned char *const planes[3],
                     const size_t strides[3], const size_t rows[3])
{
    struct jpeg_decompress_struct *j = &dec->jpeg;
    if (j->num_components != 3 || j->comps_in_scan != 3 ||
        j->data_precision != 8 || j->restart_interval || j->dct_method != JDCT_ISLOW ||
        j->Ss != 0 || j->Se != 63 || j->Ah || j->Al ||
        j->image_width % (8 * j->max_h_samp_factor) ||
        dec->src.stage != 0 || dec->src.pub.bytes_in_buffer || !jsimd_can_idct_islow())
        return 0;
    for (int c = 0; c < 3; c++) {
        jpeg_component_info *p = &j->comp_info[c];
        if (j->cur_comp_info[c] != p || p->dc_tbl_no != (c != 0) ||
            p->ac_tbl_no != (c != 0) || !p->dct_table || !p->quant_table)
            return 0;
    }
    struct huffman tables[4];
    if (!copy_codes(tables, j->dc_huff_tbl_ptrs, j->ac_huff_tbl_ptrs))
        return 0;

    /* Whole horizontal MCUs and unit chroma sampling guarantee exactly
     * this many Y blocks followed by one Cb and one Cr per column. */
    unsigned luma = (unsigned)(j->max_h_samp_factor * j->max_v_samp_factor);
    for (unsigned y = 0; y < j->total_iMCU_rows; y++) {
        output_rows(dec, group, y, planes, strides, rows);
        for (unsigned x = 0; x < j->MCUs_per_row;) {
            /* Bound live coefficients to 18 KiB even for very wide strips. */
            unsigned end = x + 24;
            if (end > j->MCUs_per_row)
                end = j->MCUs_per_row;
            JBLOCKROW blocks = read_blocks(reader, (y || x) ? NULL : tables, luma, end - x,
                                        y + 1 == j->total_iMCU_rows && end == j->MCUs_per_row);
            if (!blocks)
                return 0;
            for (; x < end; x++) {
                unsigned left = x * j->max_h_samp_factor * DCTSIZE;
                for (int r = 0; r < j->max_v_samp_factor; r++) {
                    JSAMPARRAY lines = group[0] + r * DCTSIZE;
                    write_block(j, &j->comp_info[0], *blocks++, lines, left);
                    if (j->max_h_samp_factor == 2)
                        write_block(j, &j->comp_info[0], *blocks++, lines, left + DCTSIZE);
                }
                write_block(j, &j->comp_info[1], *blocks++, group[1], x * DCTSIZE);
                write_block(j, &j->comp_info[2], *blocks++, group[2], x * DCTSIZE);
            }
        }
    }
    return 1;
}

/* Returns 0 on success, -1 on corrupt/mismatched input (caller resets handle),
 * -2 if stride fits downsampled_width but not width_in_blocks * DCTSIZE
 * (caller may fall back to TurboJPEG). */
int teleport_planar_decode(struct decoder *dec,
                           const unsigned char *header, size_t header_len,
                           const unsigned char *entropy, size_t entropy_len,
                           unsigned int plane_count,
                           unsigned char *const planes[3],
                           const size_t strides[3],
                           const size_t rows[3], void *reader, read_blocks_fn read_blocks)
{
    struct jpeg_decompress_struct *jpeg = &dec->jpeg;
    if (setjmp(dec->bailout))
        return -1;

    dec->src.pub.next_input_byte = header;
    dec->src.pub.bytes_in_buffer = header_len;
    dec->src.seg1 = entropy;
    dec->src.seg1_len = entropy_len;
    dec->src.stage = 0;
    /* Never inherit a restart interval from an earlier decode. */
    jpeg->restart_interval = 0;

    if (jpeg_read_header(jpeg, TRUE) != JPEG_HEADER_OK) {
        jpeg_abort_decompress(jpeg);
        return -1;
    }
    if (jpeg->progressive_mode || jpeg->arith_code) {
        jpeg_abort_decompress(jpeg);
        return -1;
    }
    int comps = jpeg->num_components;
    if (comps != (int)plane_count || (comps != 1 && comps != 3)) {
        jpeg_abort_decompress(jpeg);
        return -1;
    }
    if (comps == 1) {
        if (jpeg->jpeg_color_space != JCS_GRAYSCALE) {
            jpeg_abort_decompress(jpeg);
            return -1;
        }
    } else {
        if (jpeg->jpeg_color_space != JCS_YCbCr) {
            jpeg_abort_decompress(jpeg);
            return -1;
        }
        if (jpeg->comp_info[0].h_samp_factor > 2 || jpeg->comp_info[0].v_samp_factor > 2 ||
            jpeg->comp_info[1].h_samp_factor != 1 || jpeg->comp_info[1].v_samp_factor != 1 ||
            jpeg->comp_info[2].h_samp_factor != 1 || jpeg->comp_info[2].v_samp_factor != 1) {
            jpeg_abort_decompress(jpeg);
            return -2;
        }
    }

    jpeg->out_color_space = jpeg->jpeg_color_space;
    jpeg->raw_data_out = TRUE;
    jpeg->do_fancy_upsampling = FALSE;
    jpeg_calc_output_dimensions(jpeg);

    size_t max_blk_w = 0;
    for (int p = 0; p < comps; p++) {
        size_t down_w = (size_t)jpeg->comp_info[p].downsampled_width;
        size_t down_h = (size_t)jpeg->comp_info[p].downsampled_height;
        size_t blk_w = (size_t)jpeg->comp_info[p].width_in_blocks * DCTSIZE;
        if (down_w == 0 || down_h == 0 || down_w > strides[p] || down_h > rows[p]) {
            jpeg_abort_decompress(jpeg);
            return -1;
        }
        if (blk_w > strides[p]) {
            jpeg_abort_decompress(jpeg);
            return -2;
        }
        if (blk_w > max_blk_w)
            max_blk_w = blk_w;
    }
    if (max_blk_w > dec->discard_cap) {
        unsigned char *buf = realloc(dec->discard_row, max_blk_w);
        if (!buf) {
            jpeg_abort_decompress(jpeg);
            return -1;
        }
        dec->discard_row = buf;
        dec->discard_cap = max_blk_w;
    }

    jpeg_start_decompress(jpeg);

    JSAMPROW row_ptrs[3][MAX_SAMP_FACTOR * DCTSIZE];
    JSAMPARRAY group[3] = {row_ptrs[0], row_ptrs[1], row_ptrs[2]};
    /* The reader borrows the scan separately. A miss leaves libjpeg's
     * input untouched, so read_raw_data can overwrite even a partial row. */
    if (read_scan(dec, reader, read_blocks, group, planes, strides, rows)) {
        jpeg_abort_decompress(jpeg);
        return 0;
    }

    unsigned mcu_h = jpeg->max_v_samp_factor * DCTSIZE;
    while (jpeg->output_scanline < jpeg->output_height) {
        output_rows(dec, group, jpeg->output_scanline / mcu_h, planes, strides, rows);
        if (jpeg_read_raw_data(jpeg, group, mcu_h) == 0) {
            jpeg_abort_decompress(jpeg);
            return -1;
        }
    }
    jpeg_finish_decompress(jpeg);
    return 0;
}
