# tailsound

Windows PC에서 나는 소리를 Tailscale을 통해 폰 브라우저로 듣는 프로그램입니다. 화면은 보내지 않고 소리만 보냅니다.

*Hear a Windows PC's audio on your phone's browser over Tailscale — audio only, with sync control, lossless FLAC and a tray icon.*

## 이런 때 씁니다

- 다른 PC에서 원격 데스크톱(RDP, Guacamole 등)으로 접속해 쓰는데, 그 PC에 스피커나 이어폰을 꽂을 수 없을 때
- 화면은 큰 모니터로 보고, 소리는 폰과 이어폰으로 듣고 싶을 때
- 원격 화면 공유로 소리를 받으면 영상까지 받아서 모바일 데이터가 많이 들 때

## 동작 방식

```
PC 세션의 기본 출력 장치 ──(WASAPI 루프백)──> tailsound ──> 127.0.0.1:8765
                                                              │
                         tailscale serve (HTTPS, tailnet 전용) ┘
                                                              │
                                폰 브라우저 https://<PC 이름>.<tailnet>.ts.net:8765
```

- PC 세션의 기본 출력 장치에서 나가는 소리를 그대로 복사해 옵니다. RDP로 접속해 있으면 그 장치가 "원격 오디오"라서, 원격 세션이 내는 소리를 그대로 받습니다. 드라이버 설치나 RDP 설정 변경은 필요 없습니다.
- 서버는 `127.0.0.1`에서만 연결을 받습니다. 폰은 `tailscale serve`가 여는 HTTPS 주소로만 들어올 수 있고, 주소에 든 접근 키가 맞아야 들을 수 있습니다.
- exe 하나로 동작합니다. 웹 페이지와 디코더가 exe 안에 들어 있습니다.

## 기능

**방식**

| 방식 | 지연 | 화면 껐을 때 | 싱크 조절 |
|---|---|---|---|
| 실시간 | 가장 짧음 (약 0.1초~) | 멈출 수 있음 | 됨 |
| 화면 꺼도 재생 | 화면 켜면 실시간과 같음, 끄면 1초 이상으로 늘림 | 미디어 재생으로 이어지게 시도 | 됨 |
| 호환 (MP3) | 1~3초, 쌓이면 자동으로 따라잡음 | 계속 재생 | 안 됨 |

**품질**

| 품질 | 형식 | 데이터 (실시간 방식) |
|---|---|---|
| 절약 | Opus 24kbps 모노 | 약 11MB/시간 |
| 보통 | Opus 48kbps 스테레오 | 약 22MB/시간 |
| 고음질 | Opus 96kbps 스테레오 | 약 43MB/시간 |
| 무손실 | FLAC 16비트, PC 샘플레이트 그대로 (변환 없음) | 약 300~700MB/시간 |

**싱크:** 소리를 40~2000ms 사이에서 늦출 수 있습니다. 원격 화면보다 소리가 빠르면 늘리고, 느리면 줄입니다.

**트레이 아이콘**

- 아이콘 색: 회색은 소리 장치 없음, 감자색은 준비됨, 초록 점은 듣는 중, 검정은 일시정지
- 폰으로 주소 옮기기: PC 화면에 QR 코드를 띄웁니다
- 주소 복사
- 체크박스: Windows 시작 시 실행, 소리 보내기, 무손실 허용
- 접근 키 새로 만들기, 로그 폴더 열기, 종료

## 필요한 것

- Windows 10 또는 11
- PC와 폰 모두에 [Tailscale](https://tailscale.com/), 같은 tailnet
- tailnet 관리 화면에서 **MagicDNS**와 **HTTPS Certificates**가 켜져 있어야 합니다 (`tailscale serve`가 HTTPS 인증서를 받는 데 필요)

그 밖에 따로 설치할 것은 없습니다. 실행 파일 하나로 동작하며, Visual C++ 재배포 패키지도 필요 없습니다.

## 설치

[Releases](https://github.com/HwangJungeon/tailsound/releases)에서 `tailsound.exe`를 받으면 1번은 건너뛰어도 됩니다. 처음 실행할 때 "Windows의 PC 보호" 창이 뜨면 **추가 정보 → 실행**을 누릅니다(코드 서명이 없어서 뜨는 경고).

1. 빌드합니다. 필요한 것은 Rust stable과 Visual Studio Build Tools(MSVC, CMake)입니다. CMake는 Opus 라이브러리를 빌드할 때 씁니다.
   ```powershell
   cargo build --release
   ```
2. `target\release\tailsound.exe`를 원하는 곳(예: `%LOCALAPPDATA%\tailsound\`)에 두고 실행합니다.
3. 실행하면 Tailscale 이름을 찾아 `tailscale serve --bg --https=8765 http://127.0.0.1:8765`를 스스로 설정합니다. Tailscale이 나중에 켜지거나 로그인해도 몇 초 안에 따라잡습니다. 문제가 있으면 트레이 툴팁과 메뉴 맨 위에 이유가 뜹니다("Tailscale이 설치되어 있지 않음", "Tailscale 로그인·연결 필요", "Tailscale HTTPS 설정 안 됨" 등). HTTPS 설정이 계속 실패하면 위 명령을 직접 실행해 보세요.
4. 트레이 메뉴에서 **Windows 시작 시 실행**을 체크합니다. 작업 스케줄러에 `tailsound` 작업이 생기고, 로그온과 RDP 접속 때 켜지며 꺼지면 다시 켜집니다. 관리자 권한은 필요 없습니다.
5. 트레이 메뉴의 **폰으로 주소 옮기기**로 QR 코드를 띄우고 폰 카메라로 찍습니다. 홈 화면에 추가해 두면 편합니다.

## 쓰는 법

1. 폰에서 Tailscale을 켜고 주소를 엽니다.
2. 재생을 누릅니다. 아이폰은 화면을 한 번 눌러야 소리가 납니다.
3. 원격 접속 프로그램에도 소리가 같이 가니, 그쪽은 음소거합니다.

## 보안

- 서버는 PC 안(`127.0.0.1`)에서만 열립니다. 바깥에서는 `tailscale serve`를 거쳐 같은 tailnet에 로그인한 기기만 닿을 수 있습니다.
- 주소에 든 접근 키가 맞아야 소리와 상태를 볼 수 있습니다. 키를 남에게 보이지 마세요. tailnet을 다른 사람과 같이 쓴다면 특히 중요합니다.
- 키가 새었다면 트레이 메뉴의 **접근 키 새로 만들기**로 바꾸세요. 기존 주소는 바로 막힙니다.

## 알아둘 점

- PC 세션의 기본 출력 장치만 잡습니다. RDP 접속이 없고 스피커도 없는 PC라면 잡을 소리가 없습니다(트레이 아이콘이 회색).
- 아이폰 Safari가 "화면 꺼도 재생"을 끝까지 이어 주는지는 iOS 버전에 따라 다를 수 있습니다. 끊기면 호환(MP3) 방식을 쓰세요.
- 잠시 소리가 없을 때도 무음을 계속 보내서 재생 시간이 어긋나지 않게 합니다.

## 개발

- `TAILSOUND_TEST_TONE=1`: 실제 소리 대신 시험음(440Hz)을 보냅니다.
- `TAILSOUND_NO_TRAY=1`: 트레이 없이 실행합니다.
- `TAILSOUND_TAILSCALE=<경로>`: `tailscale.exe` 위치를 직접 지정합니다. 기본은 `%ProgramFiles%\Tailscale\tailscale.exe`, 없으면 PATH에서 찾습니다.
- C 런타임은 정적으로 링크합니다(`.cargo/config.toml`).
- 디버그 빌드(`cargo run`)는 콘솔 창에 로그를 같이 출력합니다.
- 데이터 폴더 `%LOCALAPPDATA%\tailsound`: `key.txt`(접근 키), `url.txt`(폰 주소), `settings.json`, `tailsound.log`

## 라이선스

MIT. 함께 들어 있는 디코더 등 서드파티 구성 요소는 [THIRD_PARTY.md](THIRD_PARTY.md)를 보세요.
