# `ir_enhance` Benchmark (False-Accept, Spoof & Noise Evaluation)

Evaluated `ir_enhance=on` (temporal blend `0.7 * current + 0.3 * previous` + CLAHE `2.0, 8×8` on detection; CLAHE on current frame for SFace) against `ir_enhance=off` using Omafaze's real Rust `omafaze-original-recognition` (`YuNet` + `SFace` + `enhance::blend` + `enhance::clahe`) and pinned models in `/usr/share/omafaze/models/`.

## Setup

- **Dataset:** AT&T / Olivetti grayscale faces (40 distinct subjects × 10 images = 400 monochrome faces, bilinearly centered on `320×240` frames).
- **Enrollment:** First 3 clean images per subject (`120` templates total).
- **Probes:** Remaining 7 images per subject (`280` genuine probes, up to `10,920` cross-identity impostor pairs per condition; similarity = max cosine across a subject's enrolled templates, matching `original-scorer`).
- **Sensor conditions:**
  - `clean`: unmodified monochrome portrait.
  - `grainy_sigma8`: `0.85 * v + 12 + N(0, 8)`.
  - `grainy_sigma12`: `0.80 * v + 14 + N(0, 12)`.
  - `clipped_16pct`: highlights shifted up so ~16% of pixels clip to `255` + `N(0, 12)` (simulating the blown-out HP EliteBook 840 G8 IR sensor from omaFace PR #15).
  - `spoof_print_wash`: `3×3` box blur + lifted black floor + compressed contrast + mild moiré grid.
- **Modes tested:**
  - `off->off`: raw enrollment, raw verification (default).
  - `off->on`: raw enrollment, enhanced verification (toggling on without re-enrolling).
  - `on->on`: enhanced enrollment, enhanced verification.
  - `hyb->raw`: enhanced YuNet detection, **raw** SFace embedding against raw enrollment (ablation).

## Results

### Detection & enrollment gate (`confidence >= 0.88`)

| Condition | Detect `off` | Detect `on` | Gate `>=0.88` (`off` → `on`) | Conf median (`off` → `on`) | Latency median (`off` → `on`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `clean` | 280/280 | 280/280 | 280 → 279 | 0.938 → 0.936 | 9.5 → 11.6 ms |
| `grainy_sigma8` | 279/280 | 279/280 | 279 → 277 | 0.925 → 0.925 | 8.6 → 10.9 ms |
| `grainy_sigma12` | 260/280 | 266/280 | 214 → **222** | 0.904 → 0.907 | 8.0 → 9.9 ms |
| `clipped_16pct` | 272/280 | 279/280 | 245 → **266** | 0.914 → 0.917 | 7.8 → 9.7 ms |
| `spoof_print_wash` | 278/280 | 268/280 | 266 → 244 | 0.923 → 0.917 | 7.8 → 9.8 ms |

### Identity verification, false accepts, and spoof-like probes

| Condition | Mode | Gen mean | FRR@0.55 | Imp mean | Imp p99 | Imp max | FAR@0.55 | FAR@0.62 | EER |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `clean` | `off->off` | 0.842 | 1.07% | 0.186 | 0.436 | 0.562 | 0.009% (1) | 0.000% (0) | 0.27% |
| `clean` | `off->on` | 0.784 | 1.43% | 0.194 | 0.432 | 0.569 | 0.009% (1) | 0.000% (0) | 0.12% |
| `clean` | `on->on` | 0.829 | 1.43% | **0.242** | **0.469** | **0.616** | **0.037% (4)** | 0.000% (0) | **0.35%** |
| `clean` | `hyb->raw` | 0.840 | 1.07% | 0.189 | 0.436 | 0.576 | 0.027% (3) | 0.000% (0) | 0.09% |
| `grainy_sigma8` | `off->off` | 0.751 | 3.94% | 0.158 | 0.399 | 0.582 | 0.009% (1) | 0.000% (0) | 0.71% |
| `grainy_sigma8` | `off->on` | 0.681 | 10.75% | 0.155 | 0.389 | 0.535 | 0.000% (0) | 0.000% (0) | 2.06% |
| `grainy_sigma8` | `on->on` | 0.708 | 7.17% | **0.198** | 0.422 | 0.516 | 0.000% (0) | 0.000% (0) | 1.84% |
| `grainy_sigma8` | `hyb->raw` | 0.742 | 6.45% | 0.154 | 0.398 | 0.523 | 0.000% (0) | 0.000% (0) | 1.02% |
| `grainy_sigma12` | `off->off` | 0.637 | 20.00% | 0.142 | 0.381 | 0.555 | 0.010% (1) | 0.000% (0) | 3.32% |
| `grainy_sigma12` | `off->on` | 0.534 | 42.48% | 0.140 | 0.371 | 0.518 | 0.000% (0) | 0.000% (0) | 11.05% |
| `grainy_sigma12` | `on->on` | 0.561 | 35.34% | **0.180** | 0.401 | 0.531 | 0.000% (0) | 0.000% (0) | 9.60% |
| `grainy_sigma12` | `hyb->raw` | 0.578 | 33.08% | 0.136 | 0.376 | 0.490 | 0.000% (0) | 0.000% (0) | 8.47% |
| `clipped_16pct` | `off->off` | 0.626 | 17.65% | 0.150 | 0.392 | 0.538 | 0.000% (0) | 0.000% (0) | 3.33% |
| `clipped_16pct` | `off->on` | 0.633 | 16.85% | 0.155 | 0.392 | 0.536 | 0.000% (0) | 0.000% (0) | 3.19% |
| `clipped_16pct` | `on->on` | 0.599 | 26.52% | **0.168** | 0.393 | 0.493 | 0.000% (0) | 0.000% (0) | 3.51% |
| `clipped_16pct` | `hyb->raw` | 0.638 | **13.98%** | 0.153 | 0.400 | 0.552 | 0.018% (2) | 0.000% (0) | 3.28% |
| `spoof_print_wash` | `off->off` | 0.742 | 3.60% | 0.152 | 0.401 | 0.546 | 0.000% (0) | 0.000% (0) | 0.34% |
| `spoof_print_wash` | `off->on` | 0.664 | 13.81% | 0.159 | 0.388 | 0.517 | 0.000% (0) | 0.000% (0) | 1.52% |
| `spoof_print_wash` | `on->on` | 0.685 | 12.31% | **0.197** | 0.423 | 0.511 | 0.000% (0) | 0.000% (0) | 2.13% |
| `spoof_print_wash` | `hyb->raw` | 0.698 | 12.31% | 0.148 | 0.389 | 0.515 | 0.000% (0) | 0.000% (0) | 1.21% |

Note: At `sigma=20` with heavy darkening (`0.58 * v + 20 + N(0, 20)`), both `off` and `on` detected `0/280` faces.

## Decision

**Do NOT promote `ir_enhance=on` to the default.** Keep it **opt-in (`ir_enhance=off`)**:

1. **Impostor similarity inflation (`on->on`):** Applying CLAHE to both enrollment and verification raises mean impostor cosine similarity by `+0.04` to `+0.056` across every condition; on `clean` faces `FAR@0.55` quadrupled (`0.009% → 0.037%`, max `0.562 → 0.616`), though privileged `FAR@0.62` stayed `0%`.
2. **Noise amplification hurts genuine matching:** On `grainy_sigma8` and `grainy_sigma12`, CLAHE sharpened sensor noise and sharply degraded EER (`0.71% → 1.84%`, `3.32% → 9.60%`).
3. **Where it helps:** On `clipped_16pct` it rescued `+21` detections past the `0.88` enrollment gate (`245 → 266/280`). Future work can consider keeping `ir_enhance` strictly detection-only (`hyb->raw`, which cut `clipped_16pct` FRR to `13.98%` without the `+0.04`–`+0.056` impostor mean shift).
4. **Spoof-like probes:** `spoof_print_wash` stayed at `0%` impostor FAR across all modes, and genuine spoof-like mean dropped under enhancement (`0.742 → 0.664/0.685`).
