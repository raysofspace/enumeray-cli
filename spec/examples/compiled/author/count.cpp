#include <filesystem>
#include <fstream>

int main(int argc, char **argv) {
    if (argc != 3) {
        return 2;
    }
    const auto input = std::filesystem::path(argv[1]) / "payload.txt";
    const auto output = std::filesystem::path(argv[2]) / "bytes.txt";
    std::error_code error;
    const auto size = std::filesystem::file_size(input, error);
    if (error) {
        return 1;
    }
    std::ofstream report(output, std::ios::binary);
    report << size << '\n';
    report.close();
    return report ? 0 : 1;
}
