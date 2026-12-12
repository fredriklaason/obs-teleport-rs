/*
 * The libjpeg API lets a single-pass encoder supply its own quantization
 * tables. Keep its error handling here: no longjmp may cross a Rust frame.
 * One compressor per coding lane, used by one thread at a time.
 */
#include <setjmp.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <jpeglib.h>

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
    /* The raw row arrays below assume 16 Y rows and 8 rows each of Cb
     * and Cr. Make this explicit independently of the library defaults. */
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
 * two AC bands on luma. Spend less on mid-frequency luma, more on fine
 * lines and colour edges. The first chroma bands also protect gradients.
 * Between quality 75 and 90, interpolate from the standard steps at 75
 * so turning up quality never makes a coefficient coarser. */
static void set_quality(struct encoder *enc, int quality)
{
    static const unsigned detail[2][15] = {
        {0,  0,  0, 21, 30, 36, 47, 61, 72, 78, 79, 80, 80, 80, 80},
        {0, 16, 21, 27, 38, 46, 46, 46, 46, 46, 46, 46, 46, 46, 46}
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
    for (unsigned p = 0; p < 2; p++) {
        UINT16 *steps = jpeg->quant_tbl_ptrs[p]->quantval;
        for (unsigned i = 0; i < 64; i++) {
            unsigned target = detail[p][i / 8 + i % 8];
            unsigned step;
            if (!target) {
                step = (steps[i] * (100 - quality) + 25) / 50;
            } else if (quality < 90) {
                unsigned at75 = (steps[i] + 1) / 2;
                unsigned at90 = (target + 2) / 5;
                step = (at75 * (90 - quality) + at90 * (quality - 75) + 7) / 15;
            } else {
                step = (target * (100 - quality) + 25) / 50;
            }
            steps[i] = (UINT16)(step ? step : 1);
        }
    }
}

/* Width is a whole number of 16-pixel MCUs. The final row group may
 * be short: repeat each plane's own last row, including for 1080p. */
size_t teleport_420_encode(struct encoder *enc, unsigned width, unsigned height,
                           const unsigned char *const planes[3], const size_t strides[3],
                           int quality, unsigned char *output, size_t capacity)
{
    struct jpeg_compress_struct *jpeg = &enc->jpeg;
    if (setjmp(enc->bailout))
        return 0; /* Rust discards this compressor on error. */

    jpeg->image_width = width;
    jpeg->image_height = height;
    if (enc->quality != quality)
        set_quality(enc, quality);
    enc->dest.next_output_byte = output;
    enc->dest.free_in_buffer = capacity;
    jpeg_start_compress(jpeg, TRUE);
    for (unsigned y = 0; y < height; y += 16) {
        JSAMPROW rows[3][16];
        JSAMPARRAY group[3] = {rows[0], rows[1], rows[2]};
        for (unsigned p = 0; p < 3; p++) {
            unsigned down = p == 0 ? 1 : 2;
            unsigned last = (height - 1) / down;
            for (unsigned r = 0; r < 16 / down; r++) {
                unsigned row = y / down + r;
                /* jpeg_write_raw_data reads these rows, its API predates const. */
                rows[p][r] = (JSAMPROW)(planes[p] + strides[p] * (row < last ? row : last));
            }
        }
        if (jpeg_write_raw_data(jpeg, group, 16) != 16)
            return 0;
    }
    jpeg_finish_compress(jpeg);
    return capacity - enc->dest.free_in_buffer;
}
