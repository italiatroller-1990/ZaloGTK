# ZaloGTK

A lightweight, native Zalo client built with GTK4, LibAdwaita and Rust.

> [!WARNING]
> ZaloGTK is an unofficial client and is not affiliated with Zalo or VNG. Using unofficial clients may get your account locked or banned. Use it at your own risk, and test with a throwaway account.

> [!NOTE]
> ZaloGTK is in early development and doesn't do much yet.

## About

ZaloGTK is a Zalo client written in Rust with GTK4 and LibAdwaita. Its server-side logic was reverse engineered from the official desktop client with the help of Nvidia Nemotron 3 Ultra and Mistral Large 4, and cross-checked against existing community research (see [Acknowledgements](#acknowledgements)).

## Aim

ZaloGTK is aimed at older and weaker machines. It should run smoothly without eating up RAM and CPU.

Zalo's official desktop client is built on Electron, which is heavy on resources. The existing [Linux port of the Mac client](https://github.com/VN-Linux-Family/zalo-for-linux) is also Electron-based and was too sluggish for me to use daily, which is why this project exists.

## Inspirations

- [Discord's Project Phoenix](https://youtu.be/y1PDr15raAA?si=t8ejbOCfQM0mOAsh): a work-in-progress rewrite of the Discord client in Rust, made by Discord themselves.
- [Zalo for Linux](https://github.com/VN-Linux-Family/zalo-for-linux): a port of the Mac Zalo client to Linux. It still uses Electron.

## Acknowledgements

- [zca-js](https://github.com/RFS-ADRENO/zca-js): an unofficial Zalo API for JavaScript, used as a reference for the Zalo Web protocol.
- [ZaloDataExtractor](https://github.com/JustKemForFun/ZaloDataExtractor) and [Zalo-F12](https://github.com/ElectroHeavenVN/Zalo-F12): community tools that helped with understanding how the client works.
- [zca-rs](https://github.com/huydangg/zca-rs): rewrite of zca-js

## License

Apache 2.0