/* Compile only; do not run the Win64 object on the ARM64 host:
 * x86_64-w64-mingw32-gcc -std=c11 -Wall -Wextra -Werror -c \
 *   fixtures/pe/phoenix-cxxxii-descriptor-layout.c -o artifacts/phoenix-cxxxii-layout-witness.obj
 * The compiler executable itself must be native ARM64.
 */
#include <stddef.h>
#include <d3d12.h>
_Static_assert(sizeof(D3D12_SHADER_RESOURCE_VIEW_DESC) == 40, "SRV size");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Format) == 0, "SRV format");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, ViewDimension) == 4, "SRV dimension");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Shader4ComponentMapping) == 8, "SRV mapping");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Texture2D) == 16, "SRV texture union");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Buffer) == 16, "SRV buffer union");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Texture2D.MostDetailedMip) == 16, "SRV mip");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Texture2D.MipLevels) == 20, "SRV mip count");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Texture2D.PlaneSlice) == 24, "SRV plane");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Texture2D.ResourceMinLODClamp) == 28, "SRV LOD");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Buffer.FirstElement) == 16, "SRV buffer first");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Buffer.NumElements) == 24, "SRV buffer count");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Buffer.StructureByteStride) == 28, "SRV buffer stride");
_Static_assert(offsetof(D3D12_SHADER_RESOURCE_VIEW_DESC, Buffer.Flags) == 32, "SRV buffer flags");
_Static_assert(sizeof(D3D12_UNORDERED_ACCESS_VIEW_DESC) == 40, "UAV size");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Format) == 0, "UAV format");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, ViewDimension) == 4, "UAV dimension");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Texture2D) == 8, "UAV texture union");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer) == 8, "UAV buffer union");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer.FirstElement) == 8, "UAV first");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer.NumElements) == 16, "UAV count");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer.StructureByteStride) == 20, "UAV stride");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer.CounterOffsetInBytes) == 24, "UAV counter");
_Static_assert(offsetof(D3D12_UNORDERED_ACCESS_VIEW_DESC, Buffer.Flags) == 32, "UAV flags");
int phoenix_descriptor_layout_witness(void) { return 0; }
_Static_assert(D3D12_SRV_DIMENSION_BUFFER == 1, "SRV buffer enum");
_Static_assert(D3D12_SRV_DIMENSION_TEXTURE2D == 4, "SRV Texture2D enum");
_Static_assert(D3D12_UAV_DIMENSION_BUFFER == 1, "UAV buffer enum");
_Static_assert(D3D12_UAV_DIMENSION_TEXTURE2D == 4, "UAV Texture2D enum");
