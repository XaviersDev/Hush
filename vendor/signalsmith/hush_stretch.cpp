// Tiny C surface over Signalsmith Stretch, mono only.
#include "signalsmith-stretch.h"

using Stretch = signalsmith::stretch::SignalsmithStretch<float>;

extern "C" {

void *hush_ss_new(int block, int interval) {
    auto *s = new Stretch(1234);
    s->configure(1, block, interval, false);
    return s;
}

void hush_ss_free(void *p) { delete static_cast<Stretch *>(p); }

void hush_ss_reset(void *p) { static_cast<Stretch *>(p)->reset(); }

int hush_ss_latency(void *p) {
    auto *s = static_cast<Stretch *>(p);
    return int(s->inputLatency() + s->outputLatency());
}

void hush_ss_params(void *p, float transpose, float formant, float base_hz) {
    auto *s = static_cast<Stretch *>(p);
    s->setTransposeFactor(transpose);
    s->setFormantFactor(formant, true);
    s->setFormantBase(base_hz);
}

void hush_ss_process(void *p, const float *in, float *out, int n) {
    auto *s = static_cast<Stretch *>(p);
    const float *ins[1] = {in};
    float *outs[1] = {out};
    s->process(ins, n, outs, n);
}
}
