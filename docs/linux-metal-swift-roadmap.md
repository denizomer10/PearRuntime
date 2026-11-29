# PearRuntime Linux ARM64 Yol Haritası: Modern 64-bit Metal + Swift iOS Oyunları

**Son güncelleme:** 2026-11-29 (Faz 5.22: Linux libSystem taşınabilirlik katmanı)

Bu belge, PearRuntime'ın saf-Rust ve taşınabilir çalışma zamanı yığını ([`pear-dyld`](../rust/crates/pear-dyld), [`pear-libobjc`](../rust/crates/pear-libobjc), [`pear-swift-rt`](../rust/crates/pear-swift-rt), [`pear-foundation`](../rust/crates/pear-foundation), [`pear-metal-vk`](../rust/crates/pear-metal-vk), [`pear-host-linux`](../rust/crates/pear-host-linux), [`pear-runtime`](../rust/crates/pear-runtime)) üzerinde **Metal + Swift** kullanan modern 64-bit iOS oyunlarını (birincil doğrulama hedefi: **Genshin Impact v7.2.0**) çalıştırmak için kurulan mimari katmanları ve aşamalı ilerleme durumunu özetler.

---

## 1. Uygulanan 5 Katmanlı Mimari

`pearruntime` CLI ve `pear-runtime` yığını bugün macOS ve Linux ARM64 üzerinde aynı temiz-oda Rust çekirdeğiyle çalışır:

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│          64-bit ARM64 iOS Uygulaması (.app + @rpath/*.framework)             │
├──────────────────────────────────────────────────────────────────────────────┤
│ 1. Çoklu İmaj Yükleyici (pear-macho + pear-dyld)                             │
│    • LC_RPATH / @rpath / @executable_path / @loader_path bağımlılık grafiği  │
│    • Chained / dyld-info fixups, re-export sembol çözümleme, topolojik init  │
│    • Per-thread Darwin TLV (tlv_get_addr) ve __unwind_info / __eh_frame      │
├──────────────────────────────────────────────────────────────────────────────┤
│ 2. Darwin C / C++ / ObjC / Swift ABI Katmanı                                 │
│    • pear-runtime: libSystem/Mach/XNU, libdispatch, Apple libc++ (std::__1)  │
│    • pear-libobjc: Apple 64-bit ABI, ARC, blocks, DWARF LSDA EH, yansıma     │
│    • pear-swift-rt: Swift 5 ABI, metadata çözümleme, _TtCs12_SwiftObject     │
├──────────────────────────────────────────────────────────────────────────────┤
│ 3. Grafik & Shader Hattı (pear-metal-vk + pear-graphics + pear-image)        │
│    • Metal ObjC API (MTLDevice, MTLCommandQueue/Buffer/Encoder, CAMetalLayer)│
│    • MTLB / AIR bitcode + SPIR-V hattı ve Vulkan 1.2/1.3 (swapchain/readback)│
│    • Bit-birebir Khronos ASTC LDR çözücü, RwLock texture view aliasing       │
│    • 3D kırpma korumalı, bölmesiz özelleştirilmiş tarama-satırı rasterizer   │
├──────────────────────────────────────────────────────────────────────────────┤
│ 4. Uygulama ve Sistem Çerçeveleri                                            │
│    • pear-foundation: CoreFoundation/Foundation, NSURLSession &              │
│      NSURLConnection HTTP/HTTPS yığını (PEAR_NET_TRACE=1 desteği)            │
│    • Security (SecItem/SecKey/TLS), CFNetwork, AudioToolbox/AVAudioSession,  │
│      Accelerate, CoreMotion, GameController ve taşınabilir UIKit köprüleri   │
├──────────────────────────────────────────────────────────────────────────────┤
│ 5. Konak Platform Sınırı (pear-host → pear-host-linux / pear-host-macos)     │
│    • X11 / Wayland / AppKit pencere & yüzeyler + headless PPM döküm kipi     │
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Ölçülen Referans Tablosu (Genshin Impact v7.2.0)

[com.miHoYo.GenshinImpact-7.2.0.json](census/com.miHoYo.GenshinImpact-7.2.0.json) sayımı ile başlangıç (`2026-11-26`) ve Faz 5.19 (`2026-11-27`) `pearruntime GenshinImpact.app --list-missing-summary` ölçümlerinin karşılaştırması:

| Ölçüt | Başlangıç Ölçümü | Güncel Durum (Faz 5.19) |
| --- | --- | --- |
| Yüklenen İmaj (`images`) | Tek imaj | **3** (`GenshinImpact` + gömülü `@rpath` framework'ler) |
| Gerçeklenen Sınıf (`classes`) | Kısmi | **1.472** |
| Gerçekleşmemiş Sınıf (`unrealized`) | **236** | **0** |
| Kategori (`categories`) / Selector (`selectors`) | Kısmi | **34** / **12.556** |
| Eksik Sembol (`missing symbols`) | **2.379** (44 kütüphanede 2.828 import) | **0** (`missing symbols (0):`) |
| Saf-Rust Test Paketi (`cargo test`, 12 crate) | — | **68 / 68 geçti** (`0` hata, `0` yeni uyarı) |
| Çalışma Zamanı İlerlemesi | Başlangıçta duruyordu | `Home LoadScene` → canlı HTTPS `query_region_list` (`200 OK`, `3020 B`) → `OnConnectGlobalDispatch` → `1280×720` oyun içi UI çizimi |

Ek envanter verileri:
- **Metal Shader (`MTLB`):** 2.069 derlenmiş Metal shader kütüphanesi (`globalgamemanagers.assets`: 1.403, `resources.assets`: 666), `Data/` altında 0 adet GLSL oyun shader'ı.
- **Swift ABI + Overlay İthalatları:** 1.264 sembol (`stdlib`, `Foundation`, `_swift_*` runtime, `Dispatch`, `ObjectiveC`, `CoreGraphics`) [`pear-swift-rt`](../rust/crates/pear-swift-rt) üzerinden sıfır eksik ile çözülür.
- **Gömülü Framework'ler:** `@rpath/AstrolabeCommon.framework/AstrolabeCommon` ve `@rpath/Telemetry.framework/Telemetry` (`pear-dyld` tarafından yüklenir).

---

## 3. Aşamalı Uygulama Fazları ve Mevcut Durum

### Faz 1 — Çoklu İmaj `pear-dyld`, `libc++` ve Darwin Çekirdek ABI (**Tamamlandı**)
1. [`pear-macho`](../rust/crates/pear-macho) içinde `LC_RPATH` ayrıştırması; [`pear-dyld`](../rust/crates/pear-dyld) içinde `@rpath` / `@executable_path` / `@loader_path` bağımlılık grafiği yükleyici, topolojik başlatma sırası ve çapraz imaj sembol çözümleme tamamlandı.
2. [`pear-runtime`](../rust/crates/pear-runtime) içinde çoklu-imaj `_dyld_*` kayıt defteri, misafir `dlopen`/`dlsym`/`dladdr`, `__unwind_info` / `__eh_frame` C++ EH kaydı, `apple_libcxx` (`std::__1`), `os_unfair_lock`, `mach_vm_*`, kqueue ve `libdispatch` senkronizasyon ilkelleri eklendi.

### Faz 2 — Grafik ve Shader Motoru (`pear-metal-vk`) (**Tamamlandı**)
1. [`pear-metal-vk`](../rust/crates/pear-metal-vk) içinde Metal ObjC API (`MTLDevice`, `MTLCommandQueue`, `MTLCommandBuffer`, render/blit encoder'lar, `MTLBuffer`/`MTLTexture`, `CAMetalLayer`), Vulkan swapchain clear/present/readback ve `MTLB` / AIR bitcode + SPIR-V altyapısı kuruldu.
2. Bit-birebir Khronos ASTC LDR çözücü (`astc.rs`), `Arc<RwLock<Vec<u8>>>` canlı texture view aliasing, 3D clip/negatif-`w` korumaları, ARC bellek sahipliği ve bölmesiz (`sdiv`-siz) özelleştirilmiş tarama-satırı rasterizer eklendi.

### Faz 3 — Apple Swift ABI ve ObjC-Interop (`pear-swift-rt`) (**Tamamlandı**)
1. [`pear-swift-rt`](../rust/crates/pear-swift-rt) üzerinde temiz-oda Swift 5 ABI runtime ve `Foundation`/`Dispatch`/`ObjectiveC`/`CoreGraphics` sembol katmanı tamamlandı.
2. [`pear-libobjc`](../rust/crates/pear-libobjc) ile dinamik Swift/ObjC sınıf realizasyonu ve `_TtCs12_SwiftObject` köprüsü kurularak Genshin Impact'teki **236** unrealized sınıf **0**'a indirildi.

### Faz 4 — Taşınabilir Çerçeveler (`Foundation` / `Security` / `UIKit` / `Accelerate`) (**Tamamlandı**)
1. [`pear-foundation`](../rust/crates/pear-foundation) içinde `NSString`, koleksiyonlar, `NSMapTable`/`NSHashTable`/`NSCache`, `NSUserDefaults`, `NSRunLoop`, `NSTimeZone` ve `NSURLSession` / `NSURLConnection` HTTP/HTTPS istemcisi yazıldı.
2. [`pear-runtime`](../rust/crates/pear-runtime) içindeki `Security`, `CoreGraphics`, `CFNetwork`, `Accelerate`, `AudioToolbox`/`AVAudioSession`, `CoreMotion`, `GameController` ve taşınabilir `UIKit` köprüleriyle `GenshinImpact.app` **0 eksik sembole** ulaştı.

### Faz 5 — Genshin Impact Uçtan Uca Entegrasyon (**Faz 5.1–5.19 Tamamlandı; 5.20+ Aktif**)
- **Tamamlananlar (5.1 – 5.19):**
  - Unity `il2cpp` ve `UnityAppController` tam başlatması (`GameManager Awake -> ShowLogo -> Home LoadScene -> LoginMainPageContext OnPreInit -> InitServerDispatch`).
  - `PEAR_NET_TRACE=1` telemetrisi ve gerçek `NSURLConnection` HTTPS akışı ile `https://dispatchosglobal.yuanshen.com/query_region_list` sunucusundan `status=200`, `3020` bayt yanıt alınıp `NetworkManager OnConnectGlobalDispatch` aşamasına geçildi.
  - `NSDictionary keyEnumerator` içindeki `store()` kilitlenmesinin giderilmesiyle (`Phase 5.19`) açılış akışı ilerledi ve ilk `1280×720` oyun içi UI penceresi çizildi (`Network error / Failed to connect to the server 4204 / Confirm` diyalog ekranı).
- **Sıradaki Adımlar (Faz 5.20+; Linux durumu için Faz 5.22'ye bakın):**
  1. ~~`4204` kaynağı~~ → Faz 5.24: sunucu `retcode = -1` döndürüyor (istemci sürümü reddediliyor); emülasyon tarafında yapılacak bir şey yok.
  2. `sample` profilinde öne çıkan `rasterize_textured_span` sıcak noktası için `1:1` opak tarama-satırı `memcpy` hızlı yolunu eklemek ve donanım Vulkan / Mesa Lavapipe shader yürütmesini tam sahne çizimine taşımak.
  3. Tam doğrulamayı Linux ARM64 Vulkan penceresinde uçtan uca tekrarlamak.

### Faz 5.22 — Linux ARM64 libSystem Taşınabilirlik Katmanı (**Tamamlandı**)

macOS'ta pear-runtime'ın kendisi sağlamadığı libSystem importları konak libSystem'e (iOS ile aynı ABI) düşüyordu; Linux'ta bu düşüş glibc'ye gider. Yeni `pearruntime <app> --list-host-passthrough` ölçümüyle Genshin'de Linux'a özgü **131 eksik çağrı** ve glibc'de bulunup ABI'si farklı **~300 çağrı** belirlendi ve kapatıldı:

| Katman | Dosya | İçerik |
| --- | --- | --- |
| ABI tabloları | [`darwin_abi_tables.rs`](../rust/crates/pear-runtime/src/darwin_abi_tables.rs) | errno, sinyal, `O_*`/`F_*`, `SA_*`, `SO_*`/`TCP_*`/`IP*`, `AI_*`/`EAI_*`, `LC_*`, `_SC_*`, `RLIMIT_*` vb. — macOS SDK ve glibc başlıklarından ölçülerek üretilir ([`tools/darwin-linux-abi`](../tools/darwin-linux-abi)) |
| Darwin-özel API'ler | [`darwin_libc.rs`](../rust/crates/pear-runtime/src/darwin_libc.rs) | `OSAtomic*`/`OSSpinLock*`, `getsectiondata`/`getsegmentdata`, `_dyld_register_func_for_*`, `strhash(3)`, `unw_*`, `___chkstk_darwin`, Park–Miller `rand()`, Darwin `malloc_size` boyut sınıfları; Linux Mach katmanı: `thread_suspend`/`thread_get_state`/`task_threads` (sinyal tabanlı, GC stop-the-world için), Mach semaphore, `vm_allocate`/`vm_map` (memfd ile takma ad), `vm_region*`, `host_*`/`task_info` istatistikleri, istisna portları |
| ABI çevirisi | [`darwin_linux.rs`](../rust/crates/pear-runtime/src/darwin_linux.rs) | errno hücresi, yığından variadic (`open`/`fcntl`/`ioctl`/`syscall`/`asprintf`/`*_l`), `stat`/`dirent`/`statfs`/`statvfs`, `sigaction` + `siginfo`/`ucontext` çevirisi, 192 baytlık `jmp_buf`, `pthread_once`/rwlock başlatıcıları, soketler (`sockaddr`, `msghdr`/cmsg, sockopt, `getaddrinfo`, `getifaddrs`), locale `*_l`, `uname`/`getpwuid`/`sysconf`/`confstr`, `MADV_DONTNEED` anlamı, fenv |
| CommonCrypto | [`commoncrypto.rs`](../rust/crates/pear-runtime/src/commoncrypto.rs) | MD5/SHA-1/SHA-2, HMAC, PBKDF2, AES (ECB/CBC/CTR/CFB/OFB), `CCCryptor*` |
| Swift | [`pear-swift-rt/src/metadata.rs`](../rust/crates/pear-swift-rt/src/metadata.rs) | `swift_getOpaqueTypeConformance(2)`, `swift_getOpaqueTypeMetadata(2)`, `swift_stdlib_isStackAllocationSafe` |

Diğer Linux düzeltmeleri: guest `mmap`/`vm_allocate` istekleri iOS adres modeline uygun düşük bir arenaya (0x4_0000_0000–0xF_C000_0000) yerleşir; Darwin `dlsym` sözde tutamakları (`RTLD_DEFAULT` = -2) glibc'ye ulaşmaz; Apple sistem framework paketleri (`/System/Library/Frameworks/*.framework`) sanal olarak vardır (Unity'nin Metal seçimi); `mach_msg` alımı zaman aşımı yoksa bloklar; `memcpy` çakışmalara karşı güvenli (Apple'da `memmove` takma adı).

**Ölçülen sonuç (Linux ARM64, Debian 12 kabı, 4 vCPU / 1 GB):** `--list-missing-summary` → **0 eksik sembol**; headless açılış: imajlar → initializer'lar → `UIApplicationMain` → `SceneDelegate` → `Initializing Metal device caps` → Unity 2017.4 motoru → `GameManager Awake`, 451 kare sunum ve 1280×720 kare dökümü (Faz 5.23 ile başlık ekranına kadar). Testler: macOS **91/91**, Linux **107/107**.

**Faz 5.23 — Apple libc++ string ABI (Tamamlandı):** Linux'taki ilk açılış `.blk` çözme hatasının kökü, Apple arm64 libc++'ın *alternatif* `std::string` düzeni (`{data, size, cap|1<<63}`; kısa dizenin boyutu 23. baytta) ile Linux libc++'ın standart düzeni arasındaki farktı. Guest erişimcileri satır içi okurken satır dışı fonksiyonlar (`basic_string<wchar_t>::assign` vb.) konak libc++'ından geliyordu. Bu yüzden şifre modülünün imzalayan kimliği kontrolü (`wmemchr`/`wmemcmp` ile "miHoYo Co.,Ltd.") yanlış sonuç veriyor ve 32 baytlık anahtar farklı türüyordu. Dize taşıyan 15 libc++ girişi [`libcxx_abi.rs`](../rust/crates/pear-runtime/src/libcxx_abi.rs) içinde Apple düzeniyle yeniden yazıldı. Ek düzeltmeler: sıkıştırılmış doku formatlarında kaynak boyutu tam hesaplanıyor (PVRTC/ETC2/EAC/BC tampon sonunu aşmıyor; CPU çözücüsü olmayan formatlar atlanıyor); kilit sahipliği `pthread_self` ile tutuluyor (guest pthread anahtar yıkıcıları Rust TLS'inden sonra çalışıyor); guest thread yığınları düşük arenada. Linux sonucu: `Home LoadScene` → `LoginMainPageContext InitServerDispatch` → `query_region_list` isteği; kare dökümünde Genshin Impact başlık logosu. 1 GB'lık doğrulama kabında süreç bu noktada cgroup OOM ile sonlanıyor; daha fazla belleği olan bir Linux makinesi gerekiyor.


### Faz 5.24 — Linux eşitliği ve 4204 tanısı (**Tamamlandı**)
- 4 GB belleğe sahip bir Linux ARM64 kabında (`pear-linux-4g`) Genshin, macOS ile aynı noktaya ulaşıyor: `query_region_list` HTTPS **200 OK (3020 B)** → `NetworkManager OnConnectGlobalDispatch` → oyun içi "Network error / 4204 / Confirm" diyaloğu; 300 sn boyunca çökme yok.
- **4204 bir emülasyon hatası değil.** `PEAR_NET_DUMP_DIR` ile alınan yanıt (base64 protobuf `QueryRegionListHttpRsp`) `retcode = -1` içeriyor ve bölge listesi boş; sunucu `version=OSRELiOS7.2.0` istemcisini reddediyor. Dispatch sırasında hiç `SecKey` çağrısı yapılmıyor; RSA çözümü il2cpp tarafında yapılıyor.
- `SecKey` artık gerçek RSA kullanıyor ([`rsa.rs`](../rust/crates/pear-runtime/src/rsa.rs)): Montgomery üs alma, PKCS#1/SPKI/PKCS#8 DER, PKCS#1 v1.5 ve OAEP şifreleme/çözme, PKCS#1 v1.5 imza/doğrulama. Önceden `SecKeyDecrypt` veriyi kopyalıyor, imza doğrulamaları her zaman başarılı dönüyordu.
- Sıradaki adım: yeni bir istemci sürümüyle (veya güncel bir IPA ile) dispatch'in `retcode = 0` döndüğü durumu doğrulamak; ardından `query_cur_region` ve giriş akışı.


### Faz 5.25 — Linux X11 pencere sunumu ve libc++ ABI denetimi (**Tamamlandı**)
- Linux'ta CPU rasterizer kareleri artık Vulkan olmadan da pencereye ulaşıyor: `HostPlatform::present_pixels` son kareyi saklıyor, Linux host ana thread'deki olay döngüsünde `XPutImage` ile X11 penceresine basıyor (Xlib yalnız ana thread'den kullanılır). Xvfb altında Genshin gerçek bir X11 penceresinde 4204 diyaloğuna kadar çiziliyor.
- `--list-host-passthrough` artık **libc++ string-ABI risklerini** de listeliyor: Linux'ta konak libc++'ına düşen ve `basic_string` taşıyan importlar. Genshin için sayı 0.
- `PEAR_HOST_TRACE=1`: Linux host pencere/sunum izi.

### Faz 5.26 — Donanım hızlandırmalı rasterizasyon (Vulkan) (**Tamamlandı, ilk adım**)
- Yeni [`gpu.rs`](../rust/crates/pear-metal-vk/src/gpu.rs): çizimlerin piksel işi (rasterizasyon, en yakın komşu + tekrar örnekleme, vertex rengi çarpımı, source-over blending) artık GPU'da. Çizimler render encoder başına toplanıyor, `endEncoding` anında tek bir Vulkan render pass olarak çalışıyor; sonuç Metal dokusunun CPU belleğine geri kopyalanıyor (blit, `getBytes` ve sunum aynen çalışıyor). Kaynak dokular GPU'da önbellekte kalıyor ve yalnızca CPU tarafındaki sürüm sayacı değişince yeniden yükleniyor (`TexPixels`).
- Shader'lar elle üretilen SPIR-V (vertex: konum/UV/renk aktarımı; fragment: `texture(uv) * renk`). R8 kaynaklar `(R,R,R,1)` görünüm swizzle'ı ile, dokusuz çizimler 1×1 beyaz doku ile CPU kurallarına birebir uyuyor.
- Vulkan yükleyicisi taşınabilir sürücüleri (`VK_KHR_portability_enumeration`, `VK_KHR_portability_subset`) destekliyor; `PEAR_VULKAN_LIB=<libvulkan|libMoltenVK yolu>`, `PEAR_VULKAN=0`, `PEAR_GPU=0`, `PEAR_GPU_TRACE=1`.
- Doğrulama (Mac'te MoltenVK → Apple GPU): pear-metal-vk testlerinin 19'u da GPU yolunda geçiyor (CPU piksel eşliği testleri dahil). Genshin 450 kare: CPU yolu 62 sn duvar / 45 sn CPU, GPU yolu **31 sn / 9 sn**; 2.970 GPU pass'i, kare içeriği aynı (CPU yolundaki köşegen dikiş artefaktları GPU'da yok).
- Sınırlar: köşe işleme hâlâ CPU'daki sezgisel dönüşümle yapılıyor (gerçek vertex/fragment shader'lar çalışmıyor); her pass sonunda GPU→CPU geri okuma var; Linux'ta donanım sürücüsüyle henüz denenmedi (kapta Vulkan sürücüsü yok, CPU yoluna düşüyor).

### Faz 5.27 — AIR → SPIR-V shader çevirici (**Tamamlandı, çevirici katmanı**)
- [`bitcode.rs`](../rust/crates/pear-metal-vk/src/bitcode.rs): temiz-oda LLVM bitstream okuyucu (abbrev, BLOCKINFO, VBR/char6/dizi/blob) ve modül çözümleyici: tipler, global'ler, sabitler, meta veri (STRINGS, düğümler, adlandırılmış), fonksiyon gövdeleri ve göreli değer kimlikleri. Genshin'in 1.869 benzersiz AIR shader'ının (275 vertex, 1.594 fragment; `air64-apple-ios11.0.0`, typed pointer) **tamamı** hatasız çözümleniyor.
- [`air.rs`](../rust/crates/pear-metal-vk/src/air.rs): `air.vertex`/`air.fragment` meta verisinden giriş noktası yansıması (tampon/doku/sampler slotları, vertex girişleri, `user(TEXCOORDn)` varying'leri, render target'lar) ve SPIR-V 1.3 üretimi. Tamponlar runtime-array sarmalı `StorageBuffer` (Metal düzeni `Offset`/`ArrayStride` ile), `half` gerçek `Float16`, çok bloklu CFG'ler (döngüler dahil) döngü+switch durum makinesiyle yapılandırılmış akışa çevriliyor; AIR intrinsic'leri GLSL.std.450 ve görüntü işlemlerine eşleniyor; Metal'in Y-yukarı clip uzayı çevriliyor. Descriptor düzeni: set 0 vertex, set 1 fragment; doku `slot`, sampler `32+slot`, tampon `48+slot`, constexpr sampler `80+n`.
- Vulkan cihazı artık `shaderFloat16`, 16/8-bit depolama ve sürücünün sunduğu diğer özelliklerle açılıyor.
- `gpu::create_air_pipeline`: çevrilmiş shader'lardan gerçek Vulkan pipeline'ı kuruyor.
- Sonuç: **1.863/1.869 shader çevriliyor, bunların 1.862'si MoltenVK→Metal sürücüsünde pipeline olarak derleniyor (%99,6).** Desteklenmeyenler: yazılabilir dokular (3), `air.atomic` (1), `get_num_mip_levels` (1), yeniden yorumlanan pointer üzerinden GEP (1); derlenmeyen 1 shader SPIRV-Cross'ta "Invalid bit width" veriyor.
- Sınırlar: constexpr sampler durum kelimesi (`i64`) henüz çözülmüyor; çeviri henüz çalışma zamanına bağlı değil (çizimler hâlâ Faz 5.26'daki GPU rasterizasyon yolundan geçiyor). Sıradaki adım: Metal render pipeline state → AIR pipeline, tampon/doku/sampler bağlama, vertex descriptor formatları, derinlik/stencil ve blend durumları.

### Faz 5.28 — Çevrilmiş shader'larla gerçek çizim (**Tamamlandı, ilk sürüm**)
- [`gpu/air_exec.rs`](../rust/crates/pear-metal-vk/src/gpu/air_exec.rs): Metal çizimleri artık oyunun kendi shader'larıyla (AIR→SPIR-V) Vulkan'da çalışıyor. Çizimler encoder başına kaydediliyor (kaynaklar çizim anında, tampon içerikleri Metal'deki gibi yürütme anında), `endEncoding`'de tek render pass olarak yürütülüyor. Pipeline durumu (vertex descriptor, ek formatları, blend, write mask), depth/stencil durumu, sampler'lar, cull/winding, scissor, instancing ve indexed çizimler eşleniyor.
- Render hedefleri GPU'da gerçek formatlarında (RG11B10F, RGB10A2, RGBA16F, R32F, sRGB…) tutuluyor; derinlik/stencil yalnız GPU'da. 8-bit ve RGBA16F hedefler CPU'ya geri okunuyor; diğerleri CPU okuyucusu (blit, `getBytes`) geldiğinde talep üzerine eşitleniyor. Aynı depoyu paylaşan doku görünümleri tek GPU görüntüsünde (`MUTABLE_FORMAT`) birleşiyor.
- `objc_metal`: şimdiye kadar no-op olan encoder setter'ları (fragment tampon/byte, sampler, vertex doku, depth-stencil, cull, winding, scissor, aralıklı setter'lar, instanced çizimler) ve sampler/depth-stencil nesneleri gerçekten kaydediliyor. Descriptor sınıflarına `dealloc` eklendi: önceden serbest kalan descriptor'ın adresini alan yeni nesne eski ekleri devralıyordu.
- Constexpr sampler kelimesi gözlemle çözüldü (bit 0–8 adres modları, 9–14 filtreler). Unity'nin çalışma zamanında MSL kaynağından derlediği `mtlClear*` shader'ları için yerleşik SPIR-V eklendi.
- Sonuç (Mac, MoltenVK → Apple GPU): Genshin'in ertelenmiş render zinciri (G-buffer, aydınlatma, yarım çözünürlüklü bulanıklık piramidi, kompozit, UI) gerçek shader'larla çalışıyor; başlık ekranında 3D sahne bulanık arka plan olarak, diyalog üstte doğru çiziliyor. 450 kare 43 sn. Yalnızca kaynaktan derlenen tek bir `xlatMtlMain` pipeline'ı eski yola düşüyor.
- Hata ayıklama: `PEAR_AIR=0` (eski yol), `PEAR_GPU_TRACE=1`, `PEAR_AIR_DRAWS=1`, `PEAR_AIR_DUMP_DIR` + `PEAR_AIR_DUMP_FROM` (ara hedef dökümleri), `PEAR_MSL_DUMP_DIR` (çalışma zamanı MSL kaynakları), `PEAR_BLIT_TRACE=1`.
- Sınırlar: MSL kaynak derleyicisi yok (87 kaynak kütüphane); sıkıştırılmış dokuların bir kısmı çözülmüyor (aşırı parlak/bloklu yüzeyler); her pass senkron gönderilip bekleniyor ve renk hedefleri her pass'te geri okunuyor; MSAA, depth bias, mip seviyeleri, compute yok; Linux'ta gerçek sürücüyle denenmedi.

### Faz 5.29 — Katmanlı dokular ve tembel geri okuma (**Tamamlandı**)
- Doku deposu artık tüm dizi katmanlarını ve cube yüzlerini tutuyor (`arrayLength`, cube için 6, 3D için derinlik). `replaceRegion:…slice:` ve buffer→doku blit'leri doğru katmana/düzleme yazıyor; önceden tüm yüzler katman 0'ı eziyordu. Staging tamponundan yalnızca gereken bayt kopyalanıyor (önceden tüm tampon).
- GPU'da cube/dizi dokuları gerçek katmanlarıyla yükleniyor; görünümler doğru katman sayısıyla oluşturuluyor.
- Renk hedefleri artık her pass'te CPU'ya geri okunmuyor: GPU'da "kirli" işaretleniyor ve yalnızca bir CPU okuyucusu/yazıcısı (sunum, blit, `getBytes`, `replaceRegion`, yedek rasterizer) geldiğinde eşitleniyor; CPU tarafı tam temizleme GPU kopyasını geçersiz kılıyor.
- Genshin 450 kare: 43 sn → **40 sn**, CPU zamanı 18,7 sn → **11,6 sn**; kare içeriği aynı. Testler: macOS 109/109, Linux 125/125.

## 3b. Linux'ta Tam Uyumluluk İçin Kalan Yol (2026-11-29)

| Alan | Durum | Kalan iş |
| --- | --- | --- |
| Yükleyici, Darwin ABI, libSystem, Mach, CommonCrypto, Swift, libc++ string ABI | **Genshin için tamam** (Linux'ta 0 eksik sembol, 0 string-ABI riski, macOS ile aynı açılış) | Diğer IPA'lar Linux'ta `--list-host-passthrough` ile ölçülmeli; her yeni uygulama yeni Darwin/libc++ girişleri getirebilir |
| Ağ (HTTPS, dispatch) | **Çalışıyor** (`query_region_list` 200 OK) | Oyun sunucusu `retcode = -1` döndürüyor (istemci 7.2.0 reddi): giriş ve `query_cur_region` için güncel bir IPA gerekli. Oyun içi UDP/KCP trafiği (soket çevirisi) henüz sınanmadı |
| Grafik | **Oyunun kendi shader'larıyla GPU çizimi (Vulkan)** (Faz 5.26–5.28): Genshin başlık ekranı 3D sahnesiyle doğru | Performans (senkron pass'ler, her pass'te geri okuma, büyük tampon kopyaları); sıkıştırılmış dokular (PVRTC/ETC2/EAC/BC ve Vulkan'ın yerel ASTC'si); MSL kaynak derleme; MSAA, mip'ler, compute; doğrudan swapchain sunumu; Linux'ta gerçek Vulkan sürücüsüyle doğrulama |
| Girdi | X11 fare → dokunma eşlemesi var | Uçtan uca doğrulanmadı; klavye/metin girişi, çoklu dokunma, Linux gamepad yolu eksik |
| Ses | Doğrulanmadı | AudioToolbox/AVAudio çıkışının Linux backend'i (ALSA/PulseAudio) incelenmeli |
| Pencere sistemi | X11 çalışıyor | Wayland yüzeyi yalnızca iskelet; HiDPI, yeniden boyutlandırma, tam ekran |
| Bilinçli olarak desteklenmeyen | — | Mach istisna iletimi (crash reporter'lar), `getcontext`, `fork` (iOS gibi EPERM), `SecKeyCreateRandomKey`, `SecTrust` sertifika ayrıştırma |
| Kaynak | 4 GB ile çalışıyor | 1 GB'ta OOM; bellek ayak izi incelenebilir |

Özet: işletim sistemi/ABI katmanı Genshin için Linux'ta macOS ile eşit noktada. Oynanabilirlik için kalan işin büyük kısmı **GPU (Vulkan + shader çevirisi + doku çözücüleri)**, ardından **girdi ve ses**; içerik tarafında güncel bir istemci gerekiyor.

---

## 4. Lisans ve Temiz Oda Uyumu ([independent-runtime.md](independent-runtime.md))

- **MIT ([LICENSE](../LICENSE)):** `pear-macho`, `pear-dyld`, `pear-libobjc`, `pear-swift-rt`, `pear-foundation`, `pear-graphics`, `pear-image`, `pear-metal-vk`, `pear-runtime` ve tüm özgün `pear-*` crate'leri (çekirdek çalışma zamanında sıfır harici `crates.io` bağımlılığı ilkesiyle).
- **Apache-2.0 / LLVM & Swift:** `apple/swift`, `swift-corelibs-foundation`, `swift-corelibs-libdispatch` (`NOTICE` korunur).
- **Üçüncü Taraf ([THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)):** `PearANGLE` (BSD-3), `PearLegacyEngine` (MPL-2.0 / GPL-3.0), `PearLegacyJIT` (0BSD / Dynarmic).
- **APSL 2.0 (`xnu`, `dyld`, `objc4`):** Yalnızca temiz-oda ABI/semantik referansı olarak kullanılır; kod alınması durumunda `third_party/` altında ayrı tutulur.
