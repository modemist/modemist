# MaVo's QDC507 voice kernel modules

`qdc507_aprv3.ko` and `qdc507_voice.ko`: copied unchanged from MaVo
(<https://github.com/moluncn/mavo>, commit
`0443dfdaf8aec086fd76ba2ee9152fd908114524`, `Resources/ModuleVoice/`).
GPL-2.0 ([`../licenses/GPL-2.0.txt`](../licenses/GPL-2.0.txt)).
`MODULE-REPORT.md` is MaVo's build report, kept as it is.

Where they come from, what source exists and how Modemist uses them:
[`THIRD_PARTY_NOTICES.md`](../../THIRD_PARTY_NOTICES.md). The QDC507
profile pins both SHA-256s; replacing a file here without updating
`profiles/dji/qdc507.yaml` makes the app refuse to install it.
