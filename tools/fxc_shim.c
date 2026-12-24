#include <windows.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static wchar_t *to_wide(const char *s) {
    int n = MultiByteToWideChar(CP_UTF8, 0, s, -1, NULL, 0);
    if (n <= 0) return NULL;
    wchar_t *w = (wchar_t *)malloc((size_t)n * sizeof(wchar_t));
    if (!w) return NULL;
    MultiByteToWideChar(CP_UTF8, 0, s, -1, w, n);
    return w;
}

int main(int argc, char **argv) {
    const char *target = NULL;
    const char *entry = NULL;
    const char *out_path = NULL;
    const char *in_path = NULL;
    UINT flags = 0;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "/T") == 0 && i + 1 < argc) {
            target = argv[++i];
        } else if (strcmp(argv[i], "/E") == 0 && i + 1 < argc) {
            entry = argv[++i];
        } else if (strcmp(argv[i], "/Fo") == 0 && i + 1 < argc) {
            out_path = argv[++i];
        } else if (strcmp(argv[i], "/nologo") == 0) {
            continue;
        } else if (strcmp(argv[i], "/Od") == 0) {
            flags |= D3DCOMPILE_SKIP_OPTIMIZATION;
        } else if (strcmp(argv[i], "/Zi") == 0) {
            flags |= D3DCOMPILE_DEBUG;
        } else if (strcmp(argv[i], "/O3") == 0) {
            flags |= D3DCOMPILE_OPTIMIZATION_LEVEL3;
        } else if (argv[i][0] != '/') {
            in_path = argv[i];
        }
    }

    if (!target || !entry || !out_path || !in_path) {
        fprintf(stderr, "fxc_shim: missing required arguments (/T /E /Fo <input>)\n");
        return 1;
    }

    wchar_t *w_in = to_wide(in_path);
    if (!w_in) {
        fprintf(stderr, "fxc_shim: failed to convert input path\n");
        return 1;
    }

    ID3DBlob *code = NULL;
    ID3DBlob *errors = NULL;
    HRESULT hr = D3DCompileFromFile(
        w_in,
        NULL,
        D3D_COMPILE_STANDARD_FILE_INCLUDE,
        entry,
        target,
        flags,
        0,
        &code,
        &errors
    );
    free(w_in);

    if (errors) {
        fprintf(stderr, "%.*s\n", (int)errors->lpVtbl->GetBufferSize(errors),
                (const char *)errors->lpVtbl->GetBufferPointer(errors));
        errors->lpVtbl->Release(errors);
    }

    if (FAILED(hr) || !code) {
        fprintf(stderr, "fxc_shim: D3DCompileFromFile failed (HRESULT=0x%08lx)\n", (unsigned long)hr);
        return 1;
    }

    FILE *fp = fopen(out_path, "wb");
    if (!fp) {
        fprintf(stderr, "fxc_shim: failed to open output %s\n", out_path);
        code->lpVtbl->Release(code);
        return 1;
    }
    size_t sz = code->lpVtbl->GetBufferSize(code);
    size_t written = fwrite(code->lpVtbl->GetBufferPointer(code), 1, sz, fp);
    fclose(fp);
    code->lpVtbl->Release(code);

    if (written != sz) {
        fprintf(stderr, "fxc_shim: short write to %s\n", out_path);
        return 1;
    }
    return 0;
}
